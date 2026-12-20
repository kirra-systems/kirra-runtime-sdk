# R2 bench sensor integration

Opt-in for a single R2 on a dedicated verifier. This change does not provision
the Jetson on install. Keep drives physically inhibited throughout commissioning.
A running ROS process or Nominal parent by itself proves neither delivery nor
propagation. The software monitor represents measurements from the Jetson.
Do not claim that it independently attests sensor hardware.

## Inventory and provisioning

Use an isolated staging database first. Verify /scan and /odom rates and QoS on
domain 28. The bench profile requires both. Depth and IMU are optional at
commissioning only. Once listed, either becomes a monitored dependency.
Do not omit a required input to clear a fault. A camera on domain 29 needs a
reviewed bridge or migration before domain 28 can use its images. A missing
/diagnostics publisher means the hardware fault callback remains untested.

Create /etc/kirra/r2-sensors.json as a root-owned, read-only JSON object mapping
lidar_front and wheel_encoders to distinct measured hardware IDs. Optionally add
depth_camera and imu_primary. No keys, credentials or default hardware IDs belong
in this file. Both services must read the same inventory. Use the full current
outgoing dependency list from a verified fleet export. An empty blocked_by list
does not imply an empty dependency list.

```bash
python3 ros2_ws/src/kirra_safety/kirra_safety/r2_sensors.py \
    --inventory /etc/kirra/r2-sensors.json \
    --plan "$(cat current-r2-dependencies.json)"
```

The command generates a review plan with no network writes. Verify unique
ownership of the generic IDs. Stop on collisions, cycles, unknown prerequisites,
or concurrent graph changes. Use the existing attestation process with real
device identities and policy for every prerequisite. Never overwrite an existing
registration, substitute placeholder keys, or grant trust based on a report.
If the deployment lacks real sensor identities, leave provisioning blocked.

With an authorized operator and the report path ready, review each proposed
POST /fleet/assets/register and the single POST /fleet/dependencies. The latter
replaces the entire parent dependency list. Preserve existing edges. Asset
registration arms the telemetry watchdog immediately. Verify the durable rows
via GET /fleet/av-subsystems, inspect the graph export, and check fresh telemetry
for every sensor. An HTTP success alone is insufficient. Stop on partial failure.

## Credential boundary

The Rust diagnostics route retains its admin check. The ROS capability is
membership in the local kirra-sensors socket group. It grants authority to
report faults **and recovery** for listed sensors only. Restrict that group to
the intended service, including its children. Protect ROS publishers as well.
The adapter is privileged. It holds a dedicated revocable admin API principal
upstream, not a new native verifier role. Never put this token in ROS, argv,
robot.env, source control or logs.

1. Place the verifier behind authenticated ingress with a private backend.
   Block direct client access before enabling trusted ingress. Require the
   ingress to authenticate clients and overwrite supplied identity headers.
   Preserve the transport and posture gates. Restrict administrative console
   access separately. Keep the existing command path independently authenticated.
2. Provide a loopback HTTPS listener on 127.0.0.1 port 8443 for the report
   path only. Require a certificate with that IP SAN, signed by the dedicated
   CA at /etc/kirra/r2-report-ca.pem. Forward the bearer to the verified
   backend without logging it. The adapter never follows redirects.
3. Mint a unique admin API principal for the adapter and a separate integrator
   for the posture subscriber using /system/principals. Reusing a principal
   ID rotates its key. Save just the returned tokens in root-only files under
   /etc/kirra/credentials named r2-report-upstream and r2-posture-integrator.
4. Install r2_sensors.py as a root-owned copy at /opt/kirra/lib/r2_sensors.py.
   Create system group kirra-sensors and install both kirra-r2-sensors units
   from deploy/systemd. Enable the socket only. The adapter needs read access
   to the non-secret inventory and CA. Install the updated ROS package and
   verifier together. Example kirra-ros-stack.service drop-in follows.
   Replace the example HTTPS origin with the trusted SSE ingress, configured
   for streaming without buffering and with a CA trusted by requests.

```ini
[Service]
SupplementaryGroups=kirra-sensors
LoadCredential=posture-integrator:/etc/kirra/credentials/r2-posture-integrator
Environment=KIRRA_R2_SENSOR_MODE=socket
Environment=KIRRA_R2_POSTURE_URL=https://ingress.example.invalid
UnsetEnvironment=KIRRA_ADMIN_TOKEN
```

Provision a third, operator-scoped API principal for the command interceptor.
Set the `kirra_token` launch argument to the operator token through the
service's protected launch configuration. The launch file passes this value
to the command interceptor. Keep its generated ROS parameter file private.
Keep the command ingress on HTTPS. Never supply an admin token as a launch
override. In socket mode the sensor and posture nodes ignore the shared token.
The stack must not run admin clients. Inventory, credential or group changes require restarting affected
services. The adapter accepts one bounded packet per connection and only
returns a status. Socket failure never selects the legacy HTTP path.
Deployments outside socket mode retain their existing HTTP configuration.
The corrected JSON schema can make previously rejected writes effective.
Review sensor identities and permissions before upgrading existing clients.

## Evidence and rollback

Run from the repo root on Linux with Python, OpenSSL and stable Rust.

```bash
python3 -m unittest discover -s ros2_ws/src/kirra_safety/test -p 'test_*sensor*.py'
cargo test --locked --bin kirra_verifier_service r2_sensor_report
cargo test --locked --lib test_recalculate_and_broadcast_writes_to_cache
systemd-analyze verify deploy/systemd/kirra-r2-sensors.{service,socket}
```

Verify a non-member cannot connect, bad IDs cannot post, HTTP denials back
off, and all included IDs advance last_telemetry_ms. Test with a controlled
diagnostic publisher on an isolated bench. Confirm fault propagation from
lidar_front to r2-bench, a matching enforced LockedOut SSE transition,
and ROS /kirra/fleet_posture. Confirm the normal governed recovery process.
Each new SSE connection requests a current snapshot, including during lockout. Do not infer
readiness from a heartbeat. Check 30 minutes of stationary operation with
no unexpected restarts or authorization storms before considering motion.

For rollback, inhibit motion, stop the stack, socket and adapter, revoke
the dedicated credentials, remove the drop-in, and restore reviewed prior
builds, configuration and fleet state by the authorized recovery procedure.
Keep the audit trail. Never clear faults or relax ingress to force recovery.

## Assigning the Jetson health reporter

For scoped reported health on a dedicated SQLite verifier, send one authenticated
admin `POST /fleet/sensors/assignments` through the administrative ingress while
the verifier is active and Nominal. Enroll the `sensor_reporter` principal first.
The two named fields carry hardware IDs from the verified inventory:

```json
{
  "reporter_id": "r2-sensor-reporter",
  "lidar_front": "2026031800100047",
  "wheel_encoders": "R2-BENCH-ENC-001"
}
```

HTTP 201 means the pair and its attributed `R2SensorPairAssigned` audit event
committed together. HTTP 204 means the exact pair already exists. HTTP 409 means
the reporter is ineligible or a binding conflicts. A failed request leaves the
existing assignments intact. This grants permission to submit host observations.
Start the soak only after live receipts advance for both sensor IDs.
