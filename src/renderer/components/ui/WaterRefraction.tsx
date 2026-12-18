import React from 'react';

// Reuse a small optical map. Its channels describe horizontal/vertical
// offsets only. The browser samples the live backdrop, never a screenshot.
const reflectionCurve = '0 .175 .34 .45 .55 .64 .71 .77 .82 .87 .92 .96 1';
let map: string | undefined;

function smoothstep(start: number, end: number, value: number) {
  const t = Math.min(1, Math.max(0, (value - start) / (end - start)));
  return t * t * (3 - 2 * t);
}

function displacementMap() {
  if (map) return map;
  if (typeof CSS === 'undefined' || !CSS.supports?.('backdrop-filter', 'url(#water)')) return;
  try {
    const size = 128;
    const canvas = document.createElement('canvas');
    canvas.width = canvas.height = size;
    const ctx = canvas.getContext('2d');
    if (!ctx) return;
    const image = ctx.createImageData(size, size);
    for (let y = 0; y < size; y++) {
      for (let x = 0; x < size; x++) {
        const u = (x + .5) * 2 / size - 1;
        const v = (y + .5) * 2 / size - 1;
        const r2 = u * u + v * v;
        // Magnify the centre, then fold a reflection of the opposite
        // side into the inner rim. Fade to undistorted pixels at the edge.
        const rim = r2 + .063 * u * (u * u - 3 * v * v);
        // Spread short, nearby reflections over several pixels. Steepen
        // only the far edge so that distant colours can still reach it.
        const bend = (.052 + .31 * smoothstep(.27, .55, r2) + .128 * smoothstep(.57, .76, rim))
          * (1 - smoothstep(.73, 1, r2));
        const i = 4 * (y * size + x);
        image.data[i] = 255 * (.5 - u * bend);
        image.data[i + 1] = 255 * (.5 - v * bend);
        image.data[i + 3] = 255;
      }
    }
    ctx.putImageData(image, 0, 0);
    map = canvas.toDataURL();
    return map;
  } catch {
    return;
  }
}

export function WaterRefraction({ coreRef }: { coreRef: React.Ref<HTMLSpanElement> }) {
  const id = 'water-' + React.useId().replace(/[^a-zA-Z0-9_-]/g, '');
  const href = displacementMap();
  if (!href) return null;
  return (
    <>
      {/* Sample two diameters of the live backdrop. The central 46% matches the CSS mask. */}
      <svg width="200%" height="200%" style={{ position: 'absolute', inset: '-50%' }} aria-hidden="true">
        <defs>
          <filter id={id} x="0%" y="0%" width="100%" height="100%" colorInterpolationFilters="sRGB">
            <feImage href={href} x="27%" y="27%" width="46%" height="46%" preserveAspectRatio="none" result="offsets" />
            <feGaussianBlur in="SourceGraphic" stdDeviation=".65" result="diffuse" />
            <feColorMatrix in="diffuse" type="saturate" values="1.36" result="chroma" />
            {/* Bring faint reflected light forward without lifting black or clipping white. */}
            <feComponentTransfer in="chroma" result="light">
              <feFuncR type="table" tableValues={reflectionCurve} />
              <feFuncG type="table" tableValues={reflectionCurve} />
              <feFuncB type="table" tableValues={reflectionCurve} />
            </feComponentTransfer>
            <feDisplacementMap in="light" in2="offsets" scale="248" xChannelSelector="R" yChannelSelector="G" />
            <feGaussianBlur stdDeviation=".58" />
          </filter>
        </defs>
      </svg>
      <span ref={coreRef} aria-hidden="true" className="pos-fab__refraction" style={{ backdropFilter: `url(#${id})` }} />
    </>
  );
}
