import React from 'react';

// One set of four contact points describes both the lens and the plus.
// Top and bottom are measured from the left, right and left from the top.
const poses = [
  // time, top, right, bottom, left, tilt, width, height
  [0,   51, 52, 49, 50, -1, .994, 1.006],
  [.17, 49, 50, 52, 51,  1, 1.008, .992],
  [.35, 50, 50, 49, 50,  0, 1, 1],
  [.52, 52, 49, 51, 51, -1, 1.005, .995],
  [.69, 48, 52, 49, 50, -2, .993, 1.007],
  [.86, 50, 50, 51, 49,  0, 1, 1],
];

// Bend the four arms independently toward the corresponding bulges.
// Displacement grows quadratically from the centre, keeping the join soft.
function plusPath(top: number, right: number, bottom: number, left: number) {
  function point(x: number, y: number) {
    const dx = ((y < 0 ? top : bottom) - 50) * 2.5 * (y / 29) ** 2;
    const dy = ((x < 0 ? left : right) - 50) * 2.5 * (x / 29) ** 2;
    const sx = 1 + .05 * ((x < 0 ? bottom : top) - 50);
    const sy = 1 + .05 * ((y < 0 ? left : right) - 50);
    return `${(x * sx + dx).toFixed(2)} ${(y * sy + dy).toFixed(2)}`;
  }
  let path = 'M' + point(-8, -14);
  for (const [u, v] of [[1, 0], [0, 1], [-1, 0], [0, -1]]) {
    const p = (x: number, y: number) => point(u * x - v * y, v * x + u * y);
    path += ` Q${p(-8, -17)} ${p(-8, -21)} C${p(-8, -26)} ${p(-5, -29)} ${p(0, -29)}`
      + ` C${p(5, -29)} ${p(8, -26)} ${p(8, -21)} Q${p(8, -17)} ${p(8, -14)}`
      + ` Q${p(8, -8)} ${p(14, -8)}`;
  }
  return path + 'Z';
}

// Allow a small trailing bulge while keeping the opposite side round.
// The liquid's direction is applied separately from the idle pose.
function corner(from: number, to: number) {
  return `calc(${from}% + var(--water-pull, 0) * ${to - from}%)`;
}

const cycle = [...poses, [1, ...poses[0].slice(1)]].map(([offset, top, right, bottom, left, angle, sx, sy]) => {
  const timing = { offset, easing: 'cubic-bezier(.45,.08,.55,.92)' };
  return {
    surface: {
      ...timing,
      borderRadius: `${corner(top, 53)} ${corner(100 - top, 49)} ${corner(100 - bottom, 34)} ${corner(bottom, 50)} / `
        + `${corner(left, 53)} ${corner(right, 50)} ${corner(100 - right, 34)} ${corner(100 - left, 49)}`,
      transform: `rotate(${angle}deg) scale(${sx}, ${sy})`,
    },
    plus: { ...timing, d: `path('${plusPath(top, right, bottom, left)}')` },
  };
});
const still = plusPath(50, 50, 50, 50);

export function WaterDrop({ animated, withPlus }: { animated: boolean; withPlus: boolean }) {
  const surface = React.useRef<HTMLSpanElement>(null);
  const plus = React.useRef<SVGPathElement>(null);
  const reflection = React.useId().replace(/[^a-zA-Z0-9_-]/g, '');

  React.useLayoutEffect(() => {
    const drop = surface.current;
    if (!animated || !drop?.animate) return;
    const motion = window.matchMedia?.('(prefers-reduced-motion: reduce)');
    const options = { duration: 5350, iterations: Infinity };
    let animations: Animation[] = [];
    const stop = () => {
      for (const animation of animations) animation.cancel();
      animations = [];
    };
    const play = () => {
      stop();
      if (motion?.matches) return;
      // Both start on the same document timeline. No per-frame React work.
      animations.push(drop.animate(cycle.map(frame => frame.surface), options));
      if (plus.current) animations.push(plus.current.animate(cycle.map(frame => frame.plus), options));
    };
    play();
    motion?.addEventListener?.('change', play);
    return () => {
      motion?.removeEventListener?.('change', play);
      stop();
    };
  }, [animated, withPlus]);

  return (
    <span ref={surface} className="pos-fab__drop">
      <span className="pos-fab__fluid">
        {withPlus && (
          <svg className="pos-fab__plus" viewBox="-40 -40 80 80" focusable="false">
            <defs>
              <linearGradient id={reflection} x1="15%" y1="0%" x2="75%" y2="100%">
                <stop stopColor="var(--water-warm)" />
                <stop offset=".34" stopColor="var(--water-flare)" />
                <stop offset=".56" stopColor="var(--water-clear)" />
                <stop offset=".86" stopColor="var(--water-cool)" />
                <stop offset="1" stopColor="var(--water-flare)" />
              </linearGradient>
            </defs>
            <path ref={plus} d={still} fill={`url(#${reflection})`} />
          </svg>
        )}
        <span className="pos-fab__current" />
        <span className="pos-fab__eddy" />
      </span>
    </span>
  );
}
