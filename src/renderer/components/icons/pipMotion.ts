import { clips } from '../../assets/pip-motion.json';

export const pipScenes = [
  'peekaboo', 'knock', 'balance', 'wave', 'spin', 'escape',
  'clap', 'nap', 'sneeze', 'search', 'dance',
] as const;
type Scene = typeof pipScenes[number];

export function planPipScene(scene: Scene, laneWidth: number, size: number) {
  const frames: { pose: number; until: number; x: number }[] = [];
  let until = 0;
  const add = (pose: number, ms: number, x = 0) => {
    until += ms;
    frames.push({ pose, until, x });
  };

  // A stride covers .84 world units in the 3.2-unit orthographic frame.
  const stride = size * 0.84 / 3.2;
  const room = Math.max(0, (laneWidth - size) / 2 - 4);
  const side = scene === 'knock' ? 1 : scene === 'escape' ? -1 : 0;
  const strides = stride > 0 && room > stride * 0.75 ? Math.min(9, Math.round(room / stride)) : 0;
  const edge = side * Math.min(room, strides * stride);
  const travel = (from: number, to: number) => {
    if (from === to) return;
    const turn = to > from ? clips.turnRight : clips.turnLeft;
    const walk = to > from ? clips.walkRight : clips.walkLeft;
    for (const [id, ms] of turn) add(id, ms, from);
    const count = strides * walk.length;
    for (let i = 0; i < count; i++) {
      const [id, ms] = walk[i % walk.length];
      add(id, ms, from + (to - from) * (i + 1) / count);
    }
    for (let i = turn.length - 2; i >= 0; i--) {
      const [id, ms] = turn[i];
      add(id, ms, to);
    }
    add(0, 240, to);
  };

  travel(0, edge);
  for (const [id, ms] of clips[scene]) add(id, ms, edge);
  travel(edge, 0);
  return frames;
}

export type PipPosition = { x: number; y: number; pose: number };

// Reuse the crouch, airborne and landing poses of the escape attempt.
const takeoff = clips.escape.slice(8, 22);
const landing = clips.escape.slice(21, 35);

export const pipDropMs = 940;
const touchdown = 0.62;

export function pipDrop(t: number, distance: number): PipPosition {
  const fall = Math.min(1, t / touchdown);
  const index = Math.floor(Math.max(0, t - touchdown) / (1 - touchdown) * landing.length);
  return {
    x: 0,
    y: distance * (fall * fall - 1),
    pose: t >= 1 ? 0 : (landing[index]?.[0] ?? 0),
  };
}

export function planPipExit(
  start: PipPosition, direction: number, size: number, drop: number, bottom: number,
) {
  const drift = direction * size * 1.45;
  if (start.y < 0) {
    // Resume the same parabola from the last painted position. Continue past
    // the floor while the heading finishes its own fade.
    const elapsed = Math.sqrt(Math.max(0, 1 + start.y / drop));
    const remaining = Math.sqrt(1 + bottom / drop) - elapsed;
    const fallMs = pipDropMs * touchdown;
    const duration = Math.max(300, remaining * fallMs);
    return {
      duration,
      frame(t: number): PipPosition {
        const dt = t * duration / fallMs;
        return {
          pose: start.pose,
          x: start.x + drift * t * t,
          y: start.y + drop * dt * (2 * elapsed + dt),
        };
      },
    };
  }

  // Crouch, then leap just over a third of Pip's height before falling out.
  const lift = size * 0.34;
  const speed = 2 * Math.sqrt(lift) * (Math.sqrt(lift) + Math.sqrt(lift + bottom));
  return {
    duration: 760,
    frame(t: number): PipPosition {
      if (t === 0) return start;
      const flight = Math.max(0, (t - 0.2) / 0.8);
      return {
        pose: takeoff[Math.min(takeoff.length - 1, Math.floor(t * 30))][0],
        x: start.x + drift * flight,
        y: bottom * flight * flight - speed * flight * (1 - flight),
      };
    },
  };
}
