"""Forward-facing labelled camera for the simulated R2 room."""
import math

from workbench_sim import MAP, POINT

# The simulated camera: forward-facing, the same +/- 0.6 rad as the lidar.
CAMERA_HALF_FOV_RAD = .6
CAMERA_RANGE_M = 3.
# Scene positions in the map frame. Sightings depend on the chassis pose.
OBJECTS = {'red cup': (POINT[0] + .5, POINT[1]), 'blue box': (.3, 6.)}


def camera_sightings(x, y, yaw, now_ms):
    """What the simulated camera sees from (x, y, yaw): one record per object in view,
    in the ego frame (x forward, y left), stamped with the pose it was seen from."""
    records = []
    for label, (ox, oy) in OBJECTS.items():
        dx, dy = ox - x, oy - y
        ex = math.cos(yaw) * dx + math.sin(yaw) * dy
        ey = -math.sin(yaw) * dx + math.cos(yaw) * dy
        if ex <= 0 or math.hypot(ex, ey) > CAMERA_RANGE_M:
            continue
        if abs(math.atan2(ey, ex)) > CAMERA_HALF_FOV_RAD:
            continue
        records.append({
            'label': label, 'x_m': ex, 'y_m': ey, 'score': .9, 'seen_at_ms': now_ms,
            'pose': {'x_m': x, 'y_m': y, 'heading_rad': yaw, 'at_ms': now_ms, 'map': MAP,
                     'frame': 'map', 'localization': 'map_localized'}})
    return records
