import { liquidFragment } from './water-shader';
import { liquidMotion } from './water-motion';

const vertex = `#version 300 es
void main() {
  // One oversized triangle, no buffers or textures to upload.
  gl_Position = vec4(gl_VertexID == 1 ? 3. : -1., gl_VertexID == 2 ? 3. : -1., 0., 1.);
}`;

function link(gl: WebGL2RenderingContext) {
  const program = gl.createProgram();
  if (!program) return null;
  for (const source of [vertex, liquidFragment]) {
    const shader = gl.createShader(source === vertex ? gl.VERTEX_SHADER : gl.FRAGMENT_SHADER);
    if (!shader) {
      gl.deleteProgram(program);
      return null;
    }
    gl.shaderSource(shader, source);
    gl.compileShader(shader);
    gl.attachShader(program, shader);
    gl.deleteShader(shader);
  }
  gl.linkProgram(program);
  if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
    gl.deleteProgram(program);
    return null;
  }
  return program;
}

// One renderer per visible launcher. Never wait for the GPU in a tap handler.
export function renderLiquid(
  canvas: HTMLCanvasElement,
  ready: (active: boolean) => void,
  refraction: { readonly current: HTMLSpanElement | null },
) {
  const parent = canvas.parentElement;
  const context = canvas.getContext('webgl2', {
    alpha: true, premultipliedAlpha: true, depth: false, stencil: false,
    antialias: false, powerPreference: 'low-power', failIfMajorPerformanceCaveat: true,
  });
  if (!context || !parent) return;
  const lens = parent;
  const gl = context;
  const program = link(gl);
  if (!program) return;
  gl.useProgram(program);
  const location = (name: string) => gl.getUniformLocation(program, name);
  const u = {
    swirl: location('swirl'), screenPos: location('screenPos'), barLight: location('barLight'),
    size: location('size'), time: location('time'), night: location('night'), lag: location('lag'),
    strain: location('strain'), wake: location('wake'), current: location('current'), tap: location('tap'),
  };
  const motion = { x: 0, y: 0, a: 0, b: 0, wakeX: 0, wakeY: 0, tapX: 0, tapY: 0, popped: -2000 };
  let alive = true;
  let visible = true;
  let active = false;
  let frame = 0;
  let last = 0;
  let time = 0;
  let flowX = 0, flowY = 0;
  let slowFrames = 0;
  let circulation = 0, energy = 0;
  let night: boolean | undefined;
  let measurePosition = true;
  let coreMoving = false;

  function sizeCanvas() {
    // Bound fragment work even at 4K or on a high-DPI monitor.
    const size = Math.min(336, Math.max(224, Math.round(canvas.clientWidth * window.devicePixelRatio)));
    canvas.width = canvas.height = size;
    gl.viewport(0, 0, size, size);
    gl.uniform1f(u.size, size);
    measurePosition = true;
  }

  function stop() {
    if (!alive) return;
    alive = false;
    cancelAnimationFrame(frame);
    observer?.disconnect();
    document.removeEventListener('visibilitychange', schedule);
    window.removeEventListener('resize', resize);
    canvas.removeEventListener('webglcontextlost', fallback);
    liquidMotion.delete(lens);
    if (!gl.isContextLost()) {
      gl.useProgram(null);
      gl.deleteProgram(program);
      if (!canvas.isConnected) gl.getExtension('WEBGL_lose_context')?.loseContext();
    }
  }

  function fallback() {
    stop();
    ready(false);
  }

  function schedule() {
    cancelAnimationFrame(frame);
    last = 0;
    if (alive && visible && !document.hidden) frame = requestAnimationFrame(draw);
  }

  function resize() {
    sizeCanvas();
    schedule();
  }

  function draw(now: number) {
    if (!alive) return;
    if (gl.isContextLost()) return fallback();
    const interval = last ? now - last : 0;
    const age = (now - motion.popped) / 1000;
    const moving = age < .55 || Math.hypot(motion.x, motion.y, motion.a, motion.b) > .01;
    if (interval && interval < (moving ? 10 : 30)) {
      frame = requestAnimationFrame(draw);
      return;
    }
    // A sustained low frame rate is a reason to give the till its GPU back.
    slowFrames = interval > 85 ? slowFrames + 1 : 0;
    if (slowFrames > 18) return fallback();
    last = now;
    const dt = Math.min(.075, interval / 1000);
    time += dt;
    // A change in direction puts the water into rotation. The outer
    // surface relaxes first, then the interior sheds the remaining energy.
    const turn = flowX * motion.y - flowY * motion.x;
    circulation += (5 * turn - 2.6 * circulation) * dt;
    energy = Math.max(energy * Math.exp(-dt * 3.8),
      Math.min(1, Math.hypot(motion.x - flowX, motion.y - flowY)));
    const follow = 1 - Math.exp(-dt * 8);
    flowX += (motion.x - flowX) * follow;
    flowY += (motion.y - flowY) * follow;

    // Locate the window and the toolbar relative to the moving lens.
    // Read layout only on resize or motion, before changing the core.
    const dark = document.documentElement.classList.contains('dark');
    if (night !== dark) {
      night = dark;
      const bar = getComputedStyle(lens).getPropertyValue('--pos-s-bar').trim();
      const rgb = /^#[0-9a-f]{6}$/i.test(bar) ? parseInt(bar.slice(1), 16) : 0xfacc15;
      gl.uniform3f(u.barLight, (rgb >> 16) / 255, ((rgb >> 8) & 255) / 255, (rgb & 255) / 255);
      gl.uniform1f(u.night, dark ? 1 : 0);
    }
    if (moving || measurePosition) {
      const rect = lens.getBoundingClientRect();
      gl.uniform2f(u.screenPos, (rect.left + rect.right) / window.innerWidth - 1,
        1 - (rect.top + rect.bottom) / window.innerHeight);
      measurePosition = false;
    }
    const core = refraction.current;
    if (core && (moving || coreMoving)) {
      // Map the optical core to the same lag and area-preserving stretch
      // as the shader. The shader has an upward Y axis, CSS points down.
      const a = .43 * motion.a, b = -.43 * motion.b;
      const k = 1 / Math.sqrt(1 - a * a - b * b);
      const shift = .13 * 50 / 2; // rest radius as a percentage of the 200% sampling area
      const x = shift * motion.x, y = -shift * motion.y;
      core.style.transform = moving ? `translate(${x}%,${y}%) matrix(${k * (1 + a)},${k * b},${k * b},${k * (1 - a)},0,0)` : '';
      core.style.visibility = age < .42 ? 'hidden' : '';
      coreMoving = moving;
    }

    gl.uniform1f(u.time, time);
    gl.uniform2f(u.swirl, circulation, energy);
    gl.uniform2f(u.lag, motion.x, motion.y);
    gl.uniform2f(u.strain, motion.a, motion.b);
    gl.uniform2f(u.current, flowX, flowY);
    gl.uniform2f(u.wake, motion.wakeX, motion.wakeY);
    gl.uniform3f(u.tap, motion.tapX, motion.tapY, Math.min(age, 1));
    gl.drawArrays(gl.TRIANGLES, 0, 3);
    if (!active) {
      if (gl.getError() !== gl.NO_ERROR || gl.isContextLost()) return fallback();
      active = true;
      for (const key of ['transform', '--water-pull', '--tail-angle', '--water-skew']) lens.style.removeProperty(key);
      liquidMotion.set(lens, motion);
      ready(true);
    }
    frame = requestAnimationFrame(draw);
  }

  const observer = typeof IntersectionObserver === 'undefined' ? null : new IntersectionObserver(entries => {
    visible = entries[0].isIntersecting;
    schedule();
  });
  observer?.observe(canvas);
  canvas.addEventListener('webglcontextlost', fallback);
  document.addEventListener('visibilitychange', schedule);
  window.addEventListener('resize', resize);
  resize();
  return stop;
}
