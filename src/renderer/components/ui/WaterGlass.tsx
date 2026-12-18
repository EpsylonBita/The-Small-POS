import React from 'react';
import { renderLiquid } from './water-renderer';
import { WaterRefraction } from './WaterRefraction';

const preferFallback = '(prefers-reduced-motion: reduce), (forced-colors: active), (prefers-contrast: more)';

// The regular SVG is also the first paint. Replace it only once the first
// WebGL frame succeeds; never mount two running renderers for the same drop.
export function WaterGlass({ enabled, children }: { enabled: boolean; children: React.ReactNode }) {
  return enabled ? <AnimatedWater>{children}</AnimatedWater> : <>{children}</>;
}

function AnimatedWater({ children }: { children: React.ReactNode }) {
  const canvas = React.useRef<HTMLCanvasElement>(null);
  const core = React.useRef<HTMLSpanElement>(null);
  const [ready, setReady] = React.useState(false);

  React.useEffect(() => {
    const node = canvas.current;
    if (!node || !window.matchMedia || typeof WebGL2RenderingContext === 'undefined') return;
    const preference = window.matchMedia(preferFallback);
    let stop: (() => void) | undefined;
    const select = () => {
      stop?.();
      stop = undefined;
      setReady(false);
      if (preference.matches) return;
      try {
        stop = renderLiquid(node, setReady, core);
      } catch {
        // Some locked-down WebViews throw when creating a graphics context.
        setReady(false);
      }
    };
    select();
    preference.addEventListener('change', select);
    return () => {
      preference.removeEventListener('change', select);
      stop?.();
    };
  }, []);

  return (
    <>
      {ready && <WaterRefraction coreRef={core} />}
      <canvas ref={canvas} aria-hidden="true" className="pos-fab__water" data-ready={ready} />
      {!ready && children}
    </>
  );
}
