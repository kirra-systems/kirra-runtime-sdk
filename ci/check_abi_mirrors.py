#!/usr/bin/env python3
"""ABI mirror drift gate — the hand-copied contract surfaces must match the Rust.

Kirra's wire and ABI contracts are defined ONCE, in Rust, and then copied by
hand into the languages that cannot import Rust:

  * ``include/kirra.h``           — the public C header for ``src/ffi.rs``
                                    (verdict / posture / release codes, the
                                    ``#[repr(C)]`` structs, the prototypes).
  * ``robot/kirra_ffi.py``        — the ctypes binding of
                                    ``crates/kirra-consumer-ffi`` (refusal codes
                                    0-5 and 100-113, wire lengths, the
                                    ``#[repr(C)]`` result/health structs, every
                                    ``argtypes`` / ``restype``).
  * ``console/lib/api/types.ts``  — the console's view of the verifier's serde
                                    shapes (``FleetPosture``, ``NodeTrustState``,
                                    ``FleetNodePosture``, ``PostureStreamEvent``,
                                    ``VerifierOperationMode``).

No codegen exists, and each copy says "MUST match the Rust". This gate makes
that sentence enforced: it parses both sides and FAILS on any mismatch — a
renumbered code, a missing or extra code, a reordered or resized struct field,
a changed parameter list, a renamed enum variant. A ctypes struct that drifted
from its ``#[repr(C)]`` twin would silently misread the motor consumer's
verdict; this is the cheap, static guard against that class.

Deliberately NOT compared (they are different enums by design):

  * the C header's ``KIRRA_POSTURE_*`` (the in-process governor trust band:
    Nominal / Constrained / Shadow / LockedOut) vs the fleet ``FleetPosture``
    (Nominal / Degraded / LockedOut) the console shows;
  * ``src/ffi.rs`` ``KIRRA_ROS_REFUSE_*`` (1-6, the in-process ROS gate) vs the
    consumer's ``REF_*`` (0-5) — separate ABIs with separate numbering.

The R2 ``kirra_params.yaml`` values are validated in Rust, where the canonical
contract is visible (``src/gateway/deployment_geometry/tests.rs``); that is not
duplicated here.

Parsing is deliberately narrow (regex + ``ast``, no compiler): it understands
the shapes these files use today and FAILS LOUDLY on anything it cannot find,
so a refactor that moves a definition out of reach turns this gate red rather
than vacuously green.

Usage:
  python3 ci/check_abi_mirrors.py              # gate (CI)
  python3 ci/check_abi_mirrors.py --self-test  # prove each check can go red
"""

from __future__ import annotations

import ast
import re
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent

C_HEADER = "include/kirra.h"
RUST_FFI = "src/ffi.rs"
PY_FFI = "robot/kirra_ffi.py"
RUST_CONSUMER_FFI = "crates/kirra-consumer-ffi/src/lib.rs"
RUST_RELEASE_TOKEN_DIR = "crates/kirra-release-token/src"
TS_TYPES = "console/lib/api/types.ts"
RUST_CORE = "crates/kirra-core/src/lib.rs"
RUST_SAFETY_AUTHORITY = "crates/kirra-safety-authority/src/lib.rs"
RUST_VERIFIER = "src/verifier.rs"

# `src/ffi.rs` exports that are intentionally NOT in the public C header: the
# in-process ROS release gate is consumed from Rust / ctypes, not from C. A NEW
# export or code must either be added to the header or listed here, so the
# header cannot fall behind silently.
HEADER_EXEMPT_FUNCTIONS = frozenset(
    {
        "kirra_ros_release_gate_new",
        "kirra_ros_release_gate_free",
        "kirra_ros_release",
    }
)
HEADER_EXEMPT_CONST_PREFIXES = ("KIRRA_ROS_",)

# Code families compared between src/ffi.rs and include/kirra.h.
HEADER_CONST_PREFIXES = ("KIRRA_VERDICT_", "KIRRA_POSTURE_", "KIRRA_RELEASE_")

# Consumer refusal families: Python dict name -> Rust const prefix.
PY_REFUSAL_FAMILIES = {
    "REFUSAL_NAMES": "REF_",
    "BOUND_REFUSAL_NAMES": "BOUND_REF_",
}

# Python wire-length constants -> the Rust consumer-FFI constant they mirror.
# Python constants with no `KIRRA_` twin (frame lengths) are derived in Python
# and checked through their own expression.
PY_LENGTH_PREFIX = "KIRRA_"

# Rust enums / structs mirrored in the console types.
TS_UNION_ENUMS = {
    # TS type alias -> (rust file, rust enum)
    "FleetPostureState": (RUST_CORE, "FleetPosture"),
    "NodeTrustState": (RUST_CORE, "NodeTrustState"),
}
TS_INTERFACES = {
    # TS interface -> (rust file, rust struct, exact)
    # exact=True: field sets must be equal. exact=False: TS may omit a Rust
    # field ONLY if that field is `skip_serializing_if` (additive, optional).
    "FleetNodePosture": (RUST_SAFETY_AUTHORITY, "FleetNodePosture", True),
    "PostureStreamEvent": (RUST_VERIFIER, "PostureStreamEvent", False),
}
TS_INLINE_UNIONS = {
    # (TS interface, field) -> (rust file, rust enum)
    ("ConsoleRuntime", "mode"): (RUST_VERIFIER, "VerifierOperationMode"),
}


class GateError(Exception):
    """A definition the gate needs could not be found or understood."""


# ---------------------------------------------------------------------------
# Rust parsing
# ---------------------------------------------------------------------------

_RUST_CONST_RE = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?const\s+([A-Z][A-Z0-9_]*)\s*:\s*[\w:]+\s*=\s*([^;]+);",
    re.MULTILINE,
)


def rust_consts(src: str) -> dict[str, str]:
    """Every top-level-looking `const NAME: T = expr;` → raw expr text."""
    out: dict[str, str] = {}
    for m in _RUST_CONST_RE.finditer(src):
        expr = re.sub(r"//.*$", "", m.group(2), flags=re.MULTILINE).strip()
        out.setdefault(m.group(1), expr)
    return out


def eval_int_expr(expr: str, env: dict[str, str], _depth: int = 0) -> int:
    """Evaluate a Rust/Python integer const expression of literals, names and
    + - * (the only shapes the wire constants use). Unknown shapes raise."""
    if _depth > 20:
        raise GateError(f"const expression too deep (cycle?): {expr}")
    text = re.sub(r"(\d)_(?=\d)", r"\1", expr.strip())
    text = re.sub(r"\b(\d+)(?:usize|u8|u16|u32|u64|i32|i64)\b", r"\1", text)
    text = re.sub(r"\s+as\s+\w+", "", text)
    try:
        tree = ast.parse(text, mode="eval")
    except SyntaxError as e:
        raise GateError(f"cannot parse const expression {expr!r}: {e}") from e

    def ev(node: ast.AST) -> int:
        if isinstance(node, ast.Constant) and isinstance(node.value, int):
            return node.value
        if isinstance(node, ast.UnaryOp) and isinstance(node.op, ast.USub):
            return -ev(node.operand)
        if isinstance(node, ast.BinOp) and isinstance(node.op, (ast.Add, ast.Sub, ast.Mult)):
            a, b = ev(node.left), ev(node.right)
            if isinstance(node.op, ast.Add):
                return a + b
            if isinstance(node.op, ast.Sub):
                return a - b
            return a * b
        if isinstance(node, ast.Name):
            if node.id not in env:
                raise GateError(f"unresolved name {node.id!r} in {expr!r}")
            return eval_int_expr(env[node.id], env, _depth + 1)
        raise GateError(f"unsupported const expression {expr!r}")

    return ev(tree.body)


def _struct_body(src: str, name: str, *, require_repr_c: bool) -> str:
    m = re.search(
        r"((?:#\[[^\]]*\]\s*)*)pub\s+struct\s+" + re.escape(name) + r"\s*\{(.*?)\n\}",
        src,
        re.DOTALL,
    )
    if not m:
        raise GateError(f"Rust struct {name} not found")
    if require_repr_c and "#[repr(C)]" not in m.group(1):
        raise GateError(f"Rust struct {name} is not #[repr(C)]")
    attrs = m.group(1)
    if "rename" in attrs:
        raise GateError(f"Rust struct {name} uses serde rename — teach this gate about it")
    return m.group(2)


def rust_struct_fields(src: str, name: str, *, require_repr_c: bool = True) -> list[tuple[str, str, str]]:
    """Ordered (field, type, attrs) of `pub struct name { pub f: T, ... }`."""
    body = _struct_body(src, name, require_repr_c=require_repr_c)
    fields: list[tuple[str, str, str]] = []
    pending_attrs = ""
    for raw in body.splitlines():
        line = raw.strip()
        if not line or line.startswith("//"):
            continue
        if line.startswith("#["):
            pending_attrs += line
            continue
        fm = re.match(r"pub\s+(\w+)\s*:\s*(.+?),?\s*(?://.*)?$", line)
        if not fm:
            raise GateError(f"cannot parse field line in {name}: {line!r}")
        if "rename" in pending_attrs:
            raise GateError(f"{name}.{fm.group(1)} uses serde rename — teach this gate about it")
        fields.append((fm.group(1), fm.group(2).rstrip(",").strip(), pending_attrs))
        pending_attrs = ""
    if not fields:
        raise GateError(f"Rust struct {name} has no parsable fields")
    return fields


def rust_enum_variants(src: str, name: str) -> list[tuple[str, str | None]]:
    """Ordered (variant, payload-type-or-None) of a simple Rust enum."""
    m = re.search(
        r"((?:#\[[^\]]*\]\s*)*)pub\s+enum\s+" + re.escape(name) + r"\s*\{(.*?)\n\}",
        src,
        re.DOTALL,
    )
    if not m:
        raise GateError(f"Rust enum {name} not found")
    if "rename" in m.group(1) or ("serde" in m.group(1) and "tag" in m.group(1)):
        raise GateError(f"Rust enum {name} uses serde rename/tag — teach this gate about it")
    out: list[tuple[str, str | None]] = []
    for raw in m.group(2).splitlines():
        line = raw.strip()
        if not line or line.startswith("//"):
            continue
        if line.startswith("#["):
            if "rename" in line:
                raise GateError(f"a variant of {name} uses serde rename — teach this gate")
            continue
        vm = re.match(r"(\w+)\s*(?:\(\s*([\w:<>]+)\s*\))?\s*,?$", line)
        if not vm:
            raise GateError(f"cannot parse variant of {name}: {line!r}")
        out.append((vm.group(1), vm.group(2)))
    if not out:
        raise GateError(f"Rust enum {name} has no variants")
    return out


_RUST_FN_RE = re.compile(
    r"pub\s+(?:unsafe\s+)?extern\s+\"C\"\s+fn\s+(\w+)\s*\(([^)]*)\)\s*(?:->\s*([^{]+?))?\s*\{",
    re.DOTALL,
)


def rust_extern_fns(src: str) -> dict[str, tuple[list[str], str | None]]:
    """name -> (ordered param types, return type or None) for `extern "C" fn`."""
    out: dict[str, tuple[list[str], str | None]] = {}
    for m in _RUST_FN_RE.finditer(src):
        params_text = re.sub(r"//.*$", "", m.group(2), flags=re.MULTILINE)
        params = []
        for p in params_text.split(","):
            p = p.strip()
            if not p:
                continue
            if ":" not in p:
                raise GateError(f"cannot parse param {p!r} of {m.group(1)}")
            params.append(p.split(":", 1)[1].strip())
        ret = m.group(3).strip() if m.group(3) else None
        out[m.group(1)] = (params, ret)
    return out


_RUST_SCALARS = {"f64", "f32", "i8", "i16", "i32", "i64", "u8", "u16", "u32", "u64", "usize", "isize"}


def rust_type(t: str) -> tuple:
    """Canonical type: ('s', scalar) | ('p', mutable, pointee) | ('n', name)."""
    t = " ".join(t.split())
    pm = re.match(r"\*(const|mut)\s+(.+)$", t)
    if pm:
        pointee = pm.group(2).split("::")[-1].strip()
        return ("p", pm.group(1) == "mut", pointee)
    t = t.split("::")[-1]
    if t in _RUST_SCALARS:
        return ("s", t)
    return ("n", t)


# ---------------------------------------------------------------------------
# C header parsing
# ---------------------------------------------------------------------------

_C_SCALARS = {
    "double": "f64",
    "float": "f32",
    "int8_t": "i8",
    "int16_t": "i16",
    "int32_t": "i32",
    "int64_t": "i64",
    "uint8_t": "u8",
    "uint16_t": "u16",
    "uint32_t": "u32",
    "uint64_t": "u64",
    "size_t": "usize",
    # `int` is 32-bit on every target this ABI ships to (LP64 Linux / QNX).
    "int": "i32",
}


def strip_c_comments(src: str) -> str:
    src = re.sub(r"/\*.*?\*/", " ", src, flags=re.DOTALL)
    return re.sub(r"//[^\n]*", "", src)


def c_type(t: str) -> tuple:
    t = " ".join(t.replace("*", " * ").split())
    if "*" in t:
        base = t.replace("*", "").strip()
        const = base.startswith("const ")
        base = base.replace("const ", "").strip()
        pointee = _C_SCALARS.get(base, base)
        return ("p", not const, pointee)
    t = t.replace("const ", "").strip()
    if t in _C_SCALARS:
        return ("s", _C_SCALARS[t])
    return ("n", t)


def c_defines(src: str) -> dict[str, int]:
    out = {}
    for m in re.finditer(r"^\s*#define\s+(KIRRA_\w+)\s+(-?\d+)[uUlL]*\s*$", strip_c_comments(src), re.MULTILINE):
        out[m.group(1)] = int(m.group(2))
    return out


def c_structs(src: str) -> dict[str, list[tuple[str, tuple]]]:
    out = {}
    clean = strip_c_comments(src)
    for m in re.finditer(r"typedef\s+struct\s+(\w+)\s*\{(.*?)\}\s*(\w+)\s*;", clean, re.DOTALL):
        if m.group(1) != m.group(3):
            raise GateError(f"C struct tag {m.group(1)} != typedef {m.group(3)}")
        fields = []
        for decl in m.group(2).split(";"):
            decl = decl.strip()
            if not decl:
                continue
            fm = re.match(r"(.+?)\b(\w+)$", decl)
            if not fm:
                raise GateError(f"cannot parse C field {decl!r} in {m.group(1)}")
            fields.append((fm.group(2), c_type(fm.group(1))))
        out[m.group(1)] = fields
    return out


def c_prototypes(src: str) -> dict[str, tuple[list[tuple], tuple | None]]:
    clean = strip_c_comments(src)
    clean = re.sub(r"typedef\s+struct\s+\w+\s*\{.*?\}\s*\w+\s*;", " ", clean, flags=re.DOTALL)
    clean = re.sub(r"^\s*#.*$", " ", clean, flags=re.MULTILINE)
    out = {}
    for m in re.finditer(r"([A-Za-z_][\w\s\*]*?)\b(kirra_\w+)\s*\(([^)]*)\)\s*;", clean):
        ret = " ".join(m.group(1).split())
        params_text = m.group(3).strip()
        params = []
        if params_text and params_text != "void":
            for p in params_text.split(","):
                p = " ".join(p.replace("*", " * ").split())
                pm = re.match(r"(.+?)\b(\w+)$", p)
                if not pm:
                    raise GateError(f"cannot parse C param {p!r} of {m.group(2)}")
                params.append(c_type(pm.group(1)))
        out[m.group(2)] = (params, None if ret == "void" else c_type(ret))
    return out


# ---------------------------------------------------------------------------
# Python (ctypes) parsing — ast only, never imported or executed
# ---------------------------------------------------------------------------

_CTYPES_SCALARS = {
    "c_double": "f64",
    "c_float": "f32",
    "c_int8": "i8",
    "c_int16": "i16",
    "c_int32": "i32",
    "c_int64": "i64",
    "c_uint8": "u8",
    "c_uint16": "u16",
    "c_uint32": "u32",
    "c_uint64": "u64",
    "c_size_t": "usize",
}


def _ctypes_attr(node: ast.AST) -> str | None:
    if isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name) and node.value.id == "ctypes":
        return node.attr
    return None


def py_ctype(node: ast.AST) -> tuple | None:
    """Canonical ctypes type; ('p', None, pointee) for pointers (ctypes has no
    const), None for a `None` restype (void)."""
    if isinstance(node, ast.Constant) and node.value is None:
        return None
    attr = _ctypes_attr(node)
    if attr in _CTYPES_SCALARS:
        return ("s", _CTYPES_SCALARS[attr])
    if attr == "c_char_p":
        return ("p", None, "<bytes>")
    if attr == "c_void_p":
        return ("p", None, "<opaque>")
    if (
        isinstance(node, ast.Call)
        and _ctypes_attr(node.func) == "POINTER"
        and len(node.args) == 1
        and isinstance(node.args[0], ast.Name)
    ):
        return ("p", None, node.args[0].id)
    raise GateError(f"unsupported ctypes type expression: {ast.unparse(node)}")


def py_module(src: str) -> ast.Module:
    return ast.parse(src)


def py_int_consts(tree: ast.Module) -> dict[str, str]:
    """Module-level `NAME = <int expr>` → source of the expr."""
    out = {}
    for node in tree.body:
        if (
            isinstance(node, ast.Assign)
            and len(node.targets) == 1
            and isinstance(node.targets[0], ast.Name)
            and node.targets[0].id.isupper()
            and isinstance(node.value, (ast.Constant, ast.BinOp, ast.Name))
        ):
            if isinstance(node.value, ast.Constant) and not isinstance(node.value.value, int):
                continue
            out[node.targets[0].id] = ast.unparse(node.value)
    return out


def py_dict(tree: ast.Module, name: str) -> dict[int, str]:
    for node in tree.body:
        if (
            isinstance(node, ast.Assign)
            and len(node.targets) == 1
            and isinstance(node.targets[0], ast.Name)
            and node.targets[0].id == name
        ):
            value = ast.literal_eval(node.value)
            if not isinstance(value, dict):
                raise GateError(f"{name} is not a dict literal")
            return value
    raise GateError(f"Python dict {name} not found")


def py_structs(tree: ast.Module) -> dict[str, list[tuple[str, tuple]]]:
    out = {}
    for node in tree.body:
        if not isinstance(node, ast.ClassDef):
            continue
        if not any(_ctypes_attr(b) == "Structure" for b in node.bases):
            continue
        for stmt in node.body:
            if (
                isinstance(stmt, ast.Assign)
                and len(stmt.targets) == 1
                and isinstance(stmt.targets[0], ast.Name)
                and stmt.targets[0].id == "_fields_"
            ):
                fields = []
                for elt in stmt.value.elts:
                    fname = ast.literal_eval(elt.elts[0])
                    fields.append((fname, py_ctype(elt.elts[1])))
                out[node.name] = fields
    return out


def py_bindings(tree: ast.Module) -> dict[str, dict[str, object]]:
    """fn -> {'argtypes': [...], 'restype': ...} from `lib.<fn>.<attr> = ...`.

    `lib.a.argtypes = lib.b.argtypes` aliases are resolved after the walk."""
    out: dict[str, dict[str, object]] = {}
    aliases: list[tuple[str, str]] = []
    for node in ast.walk(tree):
        if not (isinstance(node, ast.Assign) and len(node.targets) == 1):
            continue
        tgt = node.targets[0]
        if not (
            isinstance(tgt, ast.Attribute)
            and tgt.attr in ("argtypes", "restype")
            and isinstance(tgt.value, ast.Attribute)
            and isinstance(tgt.value.value, ast.Name)
            and tgt.value.value.id == "lib"
        ):
            continue
        fn = tgt.value.attr
        entry = out.setdefault(fn, {})
        if tgt.attr == "restype":
            entry["restype"] = py_ctype(node.value)
            continue
        val = node.value
        if (
            isinstance(val, ast.Attribute)
            and val.attr == "argtypes"
            and isinstance(val.value, ast.Attribute)
        ):
            aliases.append((fn, val.value.attr))
            continue
        if not isinstance(val, (ast.List, ast.Tuple)):
            raise GateError(f"lib.{fn}.argtypes is not a list literal")
        entry["argtypes"] = [py_ctype(e) for e in val.elts]
    for fn, src in aliases:
        if "argtypes" not in out.get(src, {}):
            raise GateError(f"lib.{fn}.argtypes aliases unknown lib.{src}.argtypes")
        out[fn]["argtypes"] = out[src]["argtypes"]
    return out


# ---------------------------------------------------------------------------
# TypeScript parsing (the narrow shapes types.ts uses)
# ---------------------------------------------------------------------------


def ts_union(src: str, name: str) -> tuple[set[str], set[str]]:
    """(string members, object-member keys) of `export type name = ...`."""
    m = re.search(r"export\s+type\s+" + re.escape(name) + r"\s*=\s*([^\n]+)", src)
    if not m:
        raise GateError(f"TS type {name} not found")
    return _ts_union_members(m.group(1), name)


def _ts_union_members(text: str, what: str) -> tuple[set[str], set[str]]:
    strings = set(re.findall(r"'([^']*)'", text))
    objects = set(re.findall(r"\{\s*(\w+)\s*:", text))
    if not strings and not objects:
        raise GateError(f"TS union {what} has no members")
    return strings, objects


def ts_interface(src: str, name: str) -> dict[str, tuple[bool, str]]:
    """field -> (optional, type text) of `export interface name { ... }`."""
    m = re.search(r"export\s+interface\s+" + re.escape(name) + r"\s*\{(.*?)\n\}", src, re.DOTALL)
    if not m:
        raise GateError(f"TS interface {name} not found")
    out = {}
    for raw in m.group(1).splitlines():
        line = raw.strip()
        if not line or line.startswith("//"):
            continue
        fm = re.match(r"(\w+)(\?)?\s*:\s*(.+?);?$", line)
        if not fm:
            raise GateError(f"cannot parse TS field in {name}: {line!r}")
        out[fm.group(1)] = (bool(fm.group(2)), fm.group(3))
    return out


# ---------------------------------------------------------------------------
# Checks — each takes the source texts and returns a list of drift messages
# ---------------------------------------------------------------------------


def check_c_header(header: str, ffi_rs: str) -> list[str]:
    errs: list[str] = []
    consts = rust_consts(ffi_rs)
    defines = c_defines(header)

    rust_codes = {}
    for name, expr in consts.items():
        if name.startswith(HEADER_CONST_PREFIXES) and not name.startswith(HEADER_EXEMPT_CONST_PREFIXES):
            rust_codes[name] = eval_int_expr(expr, consts)
    if not rust_codes:
        raise GateError(f"no KIRRA_VERDICT/POSTURE/RELEASE codes found in {RUST_FFI}")
    header_codes = {k: v for k, v in defines.items() if k.startswith(HEADER_CONST_PREFIXES)}

    for name in sorted(rust_codes.keys() - header_codes.keys()):
        errs.append(f"{C_HEADER}: missing #define {name} (= {rust_codes[name]} in {RUST_FFI})")
    for name in sorted(header_codes.keys() - rust_codes.keys()):
        errs.append(f"{C_HEADER}: #define {name} has no `pub const` in {RUST_FFI}")
    for name in sorted(rust_codes.keys() & header_codes.keys()):
        if rust_codes[name] != header_codes[name]:
            errs.append(
                f"{C_HEADER}: {name} = {header_codes[name]} but {RUST_FFI} says {rust_codes[name]}"
            )

    # Structs used by value across the boundary.
    cstructs = c_structs(header)
    for sname, cfields in sorted(cstructs.items()):
        try:
            rfields = rust_struct_fields(ffi_rs, sname)
        except GateError as e:
            errs.append(f"{C_HEADER}: struct {sname}: {e}")
            continue
        r = [(n, rust_type(t)) for n, t, _ in rfields]
        if r != cfields:
            errs.append(
                f"{C_HEADER}: struct {sname} fields {_fmt_fields(cfields)} "
                f"!= {RUST_FFI} {_fmt_fields(r)}"
            )

    # Function prototypes.
    protos = c_prototypes(header)
    fns = rust_extern_fns(ffi_rs)
    if not protos:
        raise GateError(f"no kirra_* prototypes found in {C_HEADER}")
    for fn in sorted(protos.keys() - fns.keys()):
        errs.append(f"{C_HEADER}: declares {fn}() but {RUST_FFI} exports no such extern \"C\" fn")
    for fn in sorted(fns.keys() - protos.keys() - HEADER_EXEMPT_FUNCTIONS):
        errs.append(
            f"{RUST_FFI}: exports {fn}() but {C_HEADER} does not declare it "
            f"(add a prototype, or list it in HEADER_EXEMPT_FUNCTIONS with a reason)"
        )
    for fn in sorted(protos.keys() & fns.keys()):
        cparams, cret = protos[fn]
        rparams, rret = fns[fn]
        rp = [rust_type(t) for t in rparams]
        rr = rust_type(rret) if rret else None
        if cparams != rp:
            errs.append(f"{C_HEADER}: {fn}() params {cparams} != {RUST_FFI} {rp}")
        if cret != rr:
            errs.append(f"{C_HEADER}: {fn}() returns {cret} but {RUST_FFI} returns {rr}")
    return errs


def _fmt_fields(fields) -> str:
    return "[" + ", ".join(f"{n}:{_fmt_type(t)}" for n, t in fields) + "]"


def _fmt_type(t) -> str:
    if t is None:
        return "void"
    if t[0] == "s" or t[0] == "n":
        return t[1]
    return f"*{'' if t[1] is None else ('mut ' if t[1] else 'const ')}{t[2]}"


def _py_matches_rust(py: tuple | None, rust: tuple | None, repr_c_structs: set[str]) -> bool:
    if py is None or rust is None:
        return py is None and rust is None
    if py[0] == "s":
        return rust == py
    if py[0] != "p" or rust[0] != "p":
        return False
    pointee = py[2]
    if pointee == "<bytes>":
        return rust[2] in ("u8", "i8", "c_char")
    if pointee == "<opaque>":
        # A handle: a pointer to a Rust type C never sees inside.
        return rust[2] not in _RUST_SCALARS and rust[2] not in repr_c_structs
    return rust[2] == pointee


def check_python_consumer(py_src: str, consumer_rs: str, release_token_srcs: list[str]) -> list[str]:
    errs: list[str] = []
    tree = py_module(py_src)
    consts = rust_consts(consumer_rs)
    env = dict(consts)
    for s in release_token_srcs:
        for k, v in rust_consts(s).items():
            env.setdefault(k, v)

    # Refusal code families.
    for dict_name, prefix in PY_REFUSAL_FAMILIES.items():
        py = py_dict(tree, dict_name)
        rust = {
            name[len(prefix):]: eval_int_expr(expr, env)
            for name, expr in consts.items()
            if name.startswith(prefix)
        }
        if not rust:
            raise GateError(f"no {prefix}* constants in {RUST_CONSUMER_FFI}")
        rust_by_code = {v: k for k, v in rust.items()}
        if len(rust_by_code) != len(rust):
            errs.append(f"{RUST_CONSUMER_FFI}: two {prefix}* constants share a code")
        for code in sorted(rust_by_code.keys() - py.keys()):
            errs.append(f"{PY_FFI}: {dict_name} lacks {code} ({prefix}{rust_by_code[code]})")
        for code in sorted(py.keys() - rust_by_code.keys()):
            errs.append(f"{PY_FFI}: {dict_name}[{code}] = {py[code]!r} has no {prefix}* constant")
        for code in sorted(py.keys() & rust_by_code.keys()):
            if py[code] != rust_by_code[code]:
                errs.append(
                    f"{PY_FFI}: {dict_name}[{code}] = {py[code]!r} but "
                    f"{RUST_CONSUMER_FFI} names it {prefix}{rust_by_code[code]}"
                )

    # Wire lengths.
    pyconsts = py_int_consts(tree)
    checked = 0
    for name, expr in sorted(pyconsts.items()):
        rust_name = PY_LENGTH_PREFIX + name
        if not name.endswith("_LEN") or rust_name not in consts:
            continue
        checked += 1
        pv = eval_int_expr(expr, pyconsts)
        rv = eval_int_expr(consts[rust_name], env)
        if pv != rv:
            errs.append(f"{PY_FFI}: {name} = {pv} but {RUST_CONSUMER_FFI} {rust_name} = {rv}")
    for name in sorted(k for k in consts if k.startswith(PY_LENGTH_PREFIX) and k.endswith("_LEN")):
        if name[len(PY_LENGTH_PREFIX):] not in pyconsts:
            errs.append(f"{PY_FFI}: no mirror of {RUST_CONSUMER_FFI} {name}")
    if checked == 0:
        raise GateError(f"no *_LEN constants matched between {PY_FFI} and {RUST_CONSUMER_FFI}")

    # #[repr(C)] structs.
    pstructs = py_structs(tree)
    if not pstructs:
        raise GateError(f"no ctypes.Structure classes found in {PY_FFI}")
    repr_c = set(re.findall(r"#\[repr\(C\)\]\s*(?:#\[[^\]]*\]\s*)*pub\s+struct\s+(\w+)", consumer_rs))
    for sname in sorted(repr_c - pstructs.keys()):
        errs.append(f"{PY_FFI}: no ctypes mirror of #[repr(C)] {sname}")
    for sname, pfields in sorted(pstructs.items()):
        try:
            rfields = rust_struct_fields(consumer_rs, sname)
        except GateError as e:
            errs.append(f"{PY_FFI}: class {sname}: {e}")
            continue
        r = [(n, rust_type(t)) for n, t, _ in rfields]
        if [n for n, _ in r] != [n for n, _ in pfields] or any(
            not _py_matches_rust(pt, rt, repr_c) for (_, pt), (_, rt) in zip(pfields, r)
        ):
            errs.append(
                f"{PY_FFI}: class {sname} _fields_ {_fmt_fields(pfields)} "
                f"!= {RUST_CONSUMER_FFI} {_fmt_fields(r)}"
            )

    # Function bindings.
    binds = py_bindings(tree)
    fns = rust_extern_fns(consumer_rs)
    if not fns:
        raise GateError(f"no extern \"C\" fns in {RUST_CONSUMER_FFI}")
    for fn in sorted(fns.keys() - binds.keys()):
        errs.append(f"{PY_FFI}: no ctypes binding for {RUST_CONSUMER_FFI} export {fn}()")
    for fn in sorted(binds.keys() - fns.keys()):
        errs.append(f"{PY_FFI}: binds lib.{fn} but {RUST_CONSUMER_FFI} exports no such fn")
    for fn in sorted(binds.keys() & fns.keys()):
        b = binds[fn]
        if "argtypes" not in b or "restype" not in b:
            errs.append(f"{PY_FFI}: lib.{fn} must set BOTH argtypes and restype")
            continue
        rparams, rret = fns[fn]
        rp = [rust_type(t) for t in rparams]
        pa = b["argtypes"]
        if len(pa) != len(rp) or any(not _py_matches_rust(p, r, repr_c) for p, r in zip(pa, rp)):
            errs.append(
                f"{PY_FFI}: lib.{fn}.argtypes [{', '.join(_fmt_type(t) for t in pa)}] "
                f"!= {RUST_CONSUMER_FFI} ({', '.join(_fmt_type(t) for t in rp)})"
            )
        rr = rust_type(rret) if rret else None
        if not _py_matches_rust(b["restype"], rr, repr_c):
            errs.append(
                f"{PY_FFI}: lib.{fn}.restype {_fmt_type(b['restype'])} != "
                f"{RUST_CONSUMER_FFI} return {_fmt_type(rr)}"
            )
    return errs


def check_console_types(ts_src: str, rust_srcs: dict[str, str]) -> list[str]:
    errs: list[str] = []

    def enum_sets(path: str, enum: str) -> tuple[set[str], set[str]]:
        variants = rust_enum_variants(rust_srcs[path], enum)
        units = {v for v, payload in variants if payload is None}
        newtypes = {v for v, payload in variants if payload is not None}
        return units, newtypes

    def compare(what: str, ts: tuple[set[str], set[str]], rust: tuple[set[str], set[str]], src: str) -> None:
        for v in sorted(rust[0] - ts[0]):
            errs.append(f"{TS_TYPES}: {what} lacks '{v}' ({src})")
        for v in sorted(ts[0] - rust[0]):
            errs.append(f"{TS_TYPES}: {what} has '{v}', not a unit variant in {src}")
        for v in sorted(rust[1] - ts[1]):
            errs.append(f"{TS_TYPES}: {what} lacks {{ {v}: ... }} ({src})")
        for v in sorted(ts[1] - rust[1]):
            errs.append(f"{TS_TYPES}: {what} has {{ {v}: ... }}, not a newtype variant in {src}")

    for ts_name, (path, enum) in TS_UNION_ENUMS.items():
        compare(f"type {ts_name}", ts_union(ts_src, ts_name), enum_sets(path, enum), f"{path} {enum}")

    for (iface, field), (path, enum) in TS_INLINE_UNIONS.items():
        fields = ts_interface(ts_src, iface)
        if field not in fields:
            errs.append(f"{TS_TYPES}: {iface}.{field} not found")
            continue
        compare(
            f"{iface}.{field}",
            _ts_union_members(fields[field][1], f"{iface}.{field}"),
            enum_sets(path, enum),
            f"{path} {enum}",
        )

    for iface, (path, struct, exact) in TS_INTERFACES.items():
        ts_fields = ts_interface(ts_src, iface)
        rfields = {n: attrs for n, _, attrs in rust_struct_fields(rust_srcs[path], struct, require_repr_c=False)}
        for f in sorted(ts_fields.keys() - rfields.keys()):
            errs.append(f"{TS_TYPES}: {iface}.{f} is not a field of {path} {struct}")
        for f in sorted(rfields.keys() - ts_fields.keys()):
            if exact or "skip_serializing_if" not in rfields[f]:
                errs.append(f"{TS_TYPES}: {iface} lacks always-serialized field {f} of {path} {struct}")
    return errs


# ---------------------------------------------------------------------------
# Driver
# ---------------------------------------------------------------------------


def read(rel: str) -> str:
    return (REPO_ROOT / rel).read_text(encoding="utf-8")


def load_sources() -> dict[str, object]:
    rt_dir = REPO_ROOT / RUST_RELEASE_TOKEN_DIR
    return {
        "header": read(C_HEADER),
        "ffi_rs": read(RUST_FFI),
        "py": read(PY_FFI),
        "consumer_rs": read(RUST_CONSUMER_FFI),
        "release_token": [p.read_text(encoding="utf-8") for p in sorted(rt_dir.glob("*.rs"))],
        "ts": read(TS_TYPES),
        "rust": {p: read(p) for p in (RUST_CORE, RUST_SAFETY_AUTHORITY, RUST_VERIFIER)},
    }


def run_all(s: dict[str, object]) -> list[str]:
    errs: list[str] = []
    errs += check_c_header(s["header"], s["ffi_rs"])
    errs += check_python_consumer(s["py"], s["consumer_rs"], s["release_token"])
    errs += check_console_types(s["ts"], s["rust"])
    return errs


def main(argv: list[str]) -> int:
    if "--self-test" in argv:
        # The mutation cases live in ci/test_abi_mirrors.py; run them here too
        # so a single entry point proves the gate is non-vacuous.
        import importlib.util

        spec = importlib.util.spec_from_file_location("test_abi_mirrors", REPO_ROOT / "ci" / "test_abi_mirrors.py")
        mod = importlib.util.module_from_spec(spec)
        assert spec.loader is not None
        spec.loader.exec_module(mod)
        return mod.main()
    try:
        errs = run_all(load_sources())
    except GateError as e:
        print(f"ABI mirror gate: cannot evaluate — {e}", file=sys.stderr)
        print("Fail-closed: a definition moved out of this gate's reach. Update ci/check_abi_mirrors.py.", file=sys.stderr)
        return 2
    if errs:
        print(f"ABI mirror drift: {len(errs)} mismatch(es) between Rust and its hand-written copies:\n")
        for e in errs:
            print(f"  - {e}")
        print("\nThe Rust definition is the source of truth. Fix the copy (or, if the Rust")
        print("change was a mistake, the Rust). Codes are append-only: never renumber.")
        return 1
    print(
        "ABI mirrors OK: include/kirra.h, robot/kirra_ffi.py and console/lib/api/types.ts "
        "match the Rust definitions."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
