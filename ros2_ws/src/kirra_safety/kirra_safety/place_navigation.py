"""Map-frame named places from Mick's resolved latch. No actuator interface."""
import math


def place_point(wire, map_id, started_ms, now_ms, max_age_s):
    """Return a registry point once the caller has consumed its sequence."""
    stamp = wire.get('at_ms')
    if (type(stamp) is not int or stamp <= started_ms
            or not 0 <= now_ms - stamp <= max_age_s * 1000):
        raise ValueError('expired or future destination')
    d = wire.get('destination')
    if not isinstance(d, dict) or (
            d.get('kind'), d.get('source'), d.get('frame'), d.get('map_id'),
            d.get('route_resolution'), d.get('route_waypoints')) != (
                'named_place', 'place_registry', 'map', map_id, 'none', []):
        raise ValueError('unsupported destination, map, or route')
    pose = d.get('goal_pose')
    if not isinstance(pose, dict) or not all(
            type(pose.get(k)) in (float, int) and math.isfinite(pose[k])
            for k in ('x_m', 'y_m', 'heading_rad')):
        raise ValueError('invalid destination pose')
    return pose['x_m'], pose['y_m']
