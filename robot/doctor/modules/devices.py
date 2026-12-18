"""devices — the hardware the doer layer depends on: motor serial, lidar,
camera, sound, GPIO, and the group memberships that gate access to them.
Existence + permission checks only — nothing is opened for writing.
"""
import glob
import grp
import os

from doctor.core import detail

NAME = "devices"
DESCRIPTION = "motor/lidar serial, camera, sound, GPIO devices + permissions"
DEFAULT, HEAVY, TIMEOUT_S = True, False, 10


def _in_group(name):
    try:
        return name in [g.gr_name for g in grp.getgrall() if os.getlogin() in g.gr_mem] \
            or grp.getgrgid(os.getgid()).gr_name == name
    except Exception:  # noqa: BLE001 — os.getlogin can fail under systemd
        try:
            import pwd
            user = pwd.getpwuid(os.getuid()).pw_name
            return any(user in g.gr_mem for g in grp.getgrall() if g.gr_name == name)
        except Exception:  # noqa: BLE001
            return False


def _motor_detail(motor):
    # At runtime the consumer should already own the port; the startup
    # preflight intentionally checks the opposite condition.
    try:
        st = os.stat(motor)
    except FileNotFoundError:
        return detail("motor serial", "FAIL", f"{motor} missing",
                      fix="check the USB lead + vendor udev rules (capture_from_robot.sh)")
    except OSError as exc:
        return detail("motor serial exclusivity", "UNKNOWN", f"{motor}: {exc}")

    import sys
    sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.dirname(
        os.path.abspath(__file__)))))
    try:
        import motor_authority
        auth = motor_authority.collect(motor)
        status = auth["verdict"]
        observed = ", ".join(str(h.pid) for h in auth["holders"]) or "none observed"
        info = f"{auth['resolved']} (holder PIDs: {observed}): {auth['summary']}"
    except Exception as exc:  # diagnostic failure is independent of device permissions
        status, info = "UNKNOWN", f"{motor}: authority check unavailable: {exc}"

    try:
        import serial_exclusivity
        violations = serial_exclusivity.mode_violations(st.st_mode, st.st_uid, os.geteuid(), motor)
    except Exception as exc:
        info += f"; permissions unavailable: {exc}"
        if status == "PASS":
            status = "UNKNOWN"
    else:
        if violations:
            return detail("motor serial exclusivity", "FAIL", info + "; " + "; ".join(violations),
                          fix="check robot/install/99-kirra-serial-exclusivity.rules "
                              "(consumer owner, MODE=0600)")

    fix = None
    if status == "FAIL":
        fix = "inspect the consumer and other openers (disable_vendor_autostart.sh --report)"
    return detail("motor serial exclusivity", status, info, fix=fix)


def run(ctx):
    motor = ctx["robot_env"].get("KIRRA_MOTOR_PORT", "/dev/myserial")
    details = [_motor_detail(motor)]

    # Lidar: existence + plain rw (sensor — group access is acceptable).
    path = "/dev/ydlidar"
    if os.path.exists(path):
        rw = os.access(path, os.R_OK | os.W_OK)
        details.append(detail("lidar serial", "PASS" if rw else "WARN",
                              f"{path}{'' if rw else ' (no rw access — dialout group?)'}",
                              fix=None if rw else "sudo usermod -aG dialout $USER"))
    else:
        details.append(detail("lidar serial", "WARN", f"{path} missing",
                              fix="check the USB lead + vendor udev rules (capture_from_robot.sh)"))

    cams = glob.glob("/dev/video*")
    details.append(detail("camera", "PASS" if cams else "WARN",
                          ", ".join(cams[:4]) or "no /dev/video*",
                          fix=None if cams else "check the Astra USB lead"))
    snd = glob.glob("/dev/snd/pcm*")
    details.append(detail("sound devices", "PASS" if snd else "WARN",
                          f"{len(snd)} PCM device(s)" if snd else "no /dev/snd/pcm*",
                          fix=None if snd else "plug the USB mic/speaker — R2_VOICE_AUDIO_SETUP.md §0"))
    gpio = glob.glob("/dev/gpiochip*")
    details.append(detail("GPIO chardev", "PASS" if gpio else "WARN",
                          ", ".join(gpio) or "none"))
    for g in ("audio", "gpio", "dialout"):
        details.append(detail(f"group: {g}", "PASS" if _in_group(g) else "WARN",
                              "member" if _in_group(g) else "not a member",
                              fix=None if _in_group(g) else f"sudo usermod -aG {g} $USER (re-login)"))
    return {"details": details}
