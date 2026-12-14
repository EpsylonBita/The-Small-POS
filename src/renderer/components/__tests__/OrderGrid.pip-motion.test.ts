import { describe, expect, it } from 'vitest';
import { columns, rows } from '../../assets/pip-motion.json';
import { pipDrop, pipDropMs, pipScenes, planPipExit, planPipScene } from '../icons/pipMotion';

describe('Pip in the empty order lane', () => {
  it.each(pipScenes)('finishes %s at rest without leaving the lane', scene => {
    for (const width of [215, 320, 744, 1170, 1920]) {
      const size = Math.min(244, width * 0.55);
      const frames = planPipScene(scene, width, size);
      expect(frames.at(-1)).toMatchObject({ x: 0, pose: 0 });
      expect(frames.every(({ pose, until, x }, index) => (
        pose >= 0 && pose < columns * rows &&
        until > (frames[index - 1]?.until ?? 0) &&
        Math.abs(x) + size / 2 <= width / 2
      ))).toBe(true);
    }
  });

  it('drops vertically from above the lane, accelerates, then settles at rest', () => {
    const at = (t: number) => pipDrop(t, 440);
    expect(at(0)).toMatchObject({ x: 0, y: -440 });
    expect(at(0.4).y - at(0.2).y).toBeGreaterThan(at(0.2).y - at(0).y);
    expect(at(0.65)).toMatchObject({ x: 0, y: 0 });
    expect(at(1)).toEqual({ x: 0, y: 0, pose: 0 });
  });

  it.each([-1, 1])('leaps out toward side %i from the current pose', direction => {
    const start = { x: direction * 95, y: 0, pose: 18 };
    const { frame: at } = planPipExit(start, direction, 240, 750, 280);
    expect(at(0)).toEqual(start);
    expect(at(0.45).y).toBeLessThan(-40);
    expect((at(0.7).x - start.x) * direction).toBeGreaterThan(100);
    expect(at(1).y).toBeGreaterThanOrEqual(280);
  });

  it('continues from the current height if an order interrupts the drop', () => {
    const falling = pipDrop(0.4, 750);
    const { frame: at, duration } = planPipExit(falling, 1, 240, 750, 280);
    expect(at(0)).toEqual(falling);
    expect(at(16 / duration).y).toBeCloseTo(pipDrop(0.4 + 16 / pipDropMs, 750).y);
    expect(at(1).y).toBeGreaterThanOrEqual(280 - 0.001);
  });

  it('travels on both sides and stays still horizontally for the nap', () => {
    const xs = (scene: typeof pipScenes[number]) =>
      planPipScene(scene, 940, 280).map(({ x }) => x);
    expect(Math.max(...xs('knock'))).toBeGreaterThan(280);
    expect(Math.min(...xs('escape'))).toBeLessThan(-280);
    expect(xs('nap').every(x => x === 0)).toBe(true);
  });
});
