import type { Episode } from './trace'

// Transcribed from capture.OG6JKdvT/cycle-attempt/ros-review-v2.ReJ97hlR.
// Relative verdict times are rounded as printed. No raw samples are reconstructed.
export const parkedLidar: Episode = {
  gapMs: Number(8572063899691450n - 8572053978014594n) / 1e6,
  refusalMs: 126.5,
  frameAfterReturnMs: 105.0,
  frameVerdict: 'UNHEALTHY',
  signals: [
    { topic: '/kirra/perception_speed_cap', samples: 99, deviations: 0, largestGapMs: 100.8 },
    { topic: '/cmd_vel_raw', samples: 99, deviations: 0, largestGapMs: 101.3 },
    { topic: '/odom', samples: 199, deviations: 0, largestGapMs: 51.2 },
  ],
}
