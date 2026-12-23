# Running service identity on R2

Kirra's verifier returns the shipping verifier package version on GET /health and /ready. Occy and Mick return their shipping sidecar package version on GET /health. The additive fields are `service` (kirra-verifier, occy or mick), `pkg_version` and `build_id`. The existing status values and HTTP readiness codes are preserved. On Linux the build ID is `sha256:` followed by the SHA-256 of the running executable, read once via /proc/self/exe before serving. Different binaries from the same package can have the same package version. A process that cannot identify its running image returns null for the build ID.

The Live Fleet **Software and commands** card reads operator snapshots from the directory specified by KIRRA_SOFTWARE_REPORT_DIR. Run `python3 robot/operator_report.py --watch --output-dir "$KIRRA_SOFTWARE_REPORT_DIR"` from a ROS-enabled shell to collect the normal R2 endpoints. The console must be able to read that directory. An older health endpoint can respond while showing version/build unknown. Stale reports keep the last observed identity and withhold current operating state. Mick's latest request and independent verifier verdict carry no claim about delivery or physical stopping.

## Isolated Jetson acceptance

From a separate checkout of this PR, run the following as the Jetson user with stable Rust, a native C toolchain and Node/npm installed:

```bash
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=cc
cargo build --locked -p kirra-verifier --bin kirra_verifier_service \
  -p kirra-sidecars --bin planner_service --bin mick_service
(cd console && npm ci --no-audit --no-fund)
python3 robot/test_running_identity.py --serve --console-port 3186
```

The test launches three candidate binaries on separate loopback ports with a temporary verifier database. It checks the endpoint versions against Cargo metadata, hashes the binary files independently, then verifies all three identities through the preview's /api/fleet-software endpoint. The robot label is r2-build-test. To see the card, forward local 13186 over SSH to the Jetson's 127.0.0.1:3186, open http://127.0.0.1:13186/live and scroll to Software and commands. Ctrl-C closes the preview and its test processes. Omit --serve for a single acceptance run. The production console and its normal forwarding rule can stay running during this test.
