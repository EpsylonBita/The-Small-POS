// Only a canvas that has drawn a valid frame owns its lens. Both renderers
// use the same pointer sampling and release timing without React updates.
export const liquidMotion = new WeakMap<HTMLElement, {
  x: number; y: number; a: number; b: number;
  wakeX: number; wakeY: number;
  tapX: number; tapY: number; popped: number;
}>();

// Retreat from the point of contact. Even a central tap has a slight
// directional bias, so the film ends in a crescent rather than a full ring.
export function burstWater(host: HTMLDivElement | null, tap: MouseEvent) {
  if (!host?.animate || window.matchMedia?.('(prefers-reduced-motion: reduce)').matches) return;
  const { left, top, width, height } = host.getBoundingClientRect();
  if (!width || !height) return;
  const dx = tap.detail ? (tap.clientX - left) / width - .5 : 0;
  const dy = tap.detail ? (tap.clientY - top) / height - .5 : 0;
  const distance = Math.hypot(dx, dy);
  const near = distance > .001 ? Math.atan2(dy, dx) : -Math.PI * .35;
  const far = near + Math.PI;
  const offset = Math.max(.001, Math.min(.46, distance));
  const x = Math.cos(near), y = Math.sin(near);
  const lens = host.querySelector<HTMLElement>('.pos-fab__lens');
  const liquid = lens && liquidMotion.get(lens);
  let film: Animation | undefined;
  let overlay: Animation | undefined;
  if (liquid) {
    liquid.tapX = 2 * offset * x;
    liquid.tapY = -2 * offset * y;
    liquid.popped = performance.now();
  } else {
    // Match the shader's retreating front on WebViews without WebGL.
    const hole = (progress: number) => {
      const centre = offset + .22 * progress;
      const radius = (.72 + offset) * progress;
      const rim = Array.from({ length: 48 }, (_, i) => {
        const angle = i * Math.PI / 24;
        const r = radius * (1 + .019 * Math.sin(5 * angle) + .012 * Math.cos(9 * angle));
        return `${100 * (.5 + centre * x + r * Math.cos(angle))}% ${100 * (.5 + centre * y + r * Math.sin(angle))}%`;
      });
      return `polygon(evenodd, -150% -150%, 250% -150%, 250% 250%, -150% 250%, -150% -150%, ${rim.join(', ')}, ${rim[0]})`;
    };
    const intact = hole(0);
    film = lens?.animate([
      { clipPath: intact, transform: 'scale(1)', opacity: 1 },
      { clipPath: hole(.78), transform: 'scale(1)', opacity: 1, offset: .16 },
      { clipPath: hole(1.06), transform: 'scale(1)', opacity: 0, offset: .21 },
      { clipPath: intact, transform: 'translateY(19%) scale(.18, .09)', opacity: 0, offset: .55 },
      { clipPath: intact, transform: 'translateY(-2%) scale(.92, 1.05)', opacity: .98, offset: .82 },
      { clipPath: intact, transform: 'scale(1.04, .97)', opacity: 1, offset: .91 },
      { clipPath: intact, transform: 'scale(1)', opacity: 1 },
    ], 460);
    overlay = host.querySelector('.pos-fab__overlay')?.animate([
      { opacity: 1 }, { opacity: 0, offset: .09 }, { opacity: 0, offset: .65 }, { opacity: 1 },
    ], 460);
  }

  // The picker owns visibility. This one-shot exception for the retreating
  // film ends before either renderer can reform. Direct actions still reform.
  host.dataset.rupturing = 'true';
  const collapse = host.animate([{ opacity: 1 }, { opacity: 1, offset: .76 }, { opacity: 0 }], 100);
  let cancelled = false;
  const finish = () => { if (!cancelled) delete host.dataset.rupturing; };
  collapse.finished.then(finish, finish);

  const splash = document.createElement('span');
  splash.className = 'pos-water-splash';
  splash.setAttribute('aria-hidden', 'true');
  Object.assign(splash.style, {
    left: `${left}px`, top: `${top}px`, width: `${width}px`, height: `${height}px`,
  });
  document.body.append(splash);
  const remove = () => splash.remove();
  splash.animate([{ opacity: 1 }, { opacity: 1, offset: .65 }, { opacity: 0 }], 375)
    .finished.then(remove, remove);

  const lip = document.createElement('span');
  lip.className = 'pos-water-lip';
  lip.style.rotate = `${far + Math.PI / 2}rad`;
  splash.append(lip);
  lip.animate([
    { opacity: 0, transform: 'scale(1)' },
    { opacity: .92, transform: 'scale(.92, 1)', offset: .52 },
    { opacity: 0, transform: 'translateY(-5%) scale(.47, .94)' },
  ], { delay: 42, duration: 82, fill: 'both' });

  // Small clusters leave the rim as the front reaches them. The fine beads
  // lose momentum first, while the larger ones follow a longer falling arc.
  for (const [angle, size, speed] of [
    [-2.54, 1.8, 1.35], [-1.69, 2.4, 1.26], [-1.58, 1.2, 2.1],
    [-.76, 2.9, 1.08], [-.61, 1.4, 1.83], [-.15, 3.8, 1.55],
    [-.06, 1.6, 2.3], [.28, 2.3, 1.4], [.79, 1.5, 1.94],
    [1.56, 2.2, 1.24], [1.64, 1.1, 1.84], [2.63, 1.6, 1.09],
  ]) {
    const drop = document.createElement('i');
    drop.style.width = drop.style.height = `${size}px`;
    splash.append(drop);
    const direction = far + angle + (Math.random() - .5) * .11;
    const ux = Math.cos(direction), uy = Math.sin(direction);
    const vx = speed * (ux - .32 * x), vy = speed * (uy - .32 * y);
    const delay = 25 + 30 * (1 + Math.cos(angle));
    const duration = 128 + size * 37;
    const drag = 2 + 6 / size;
    const frames = Array.from({ length: 10 }, (_, i) => {
      const t = i / 9;
      const seconds = duration * t / 1000;
      const travel = (1 - Math.exp(-drag * seconds)) / drag;
      const px = width * (.46 * ux + travel * vx);
      const py = height * (.46 * uy + travel * vy + 3.8 * seconds ** 2);
      const neck = Math.exp(-12 * t);
      const shrink = 1 - .8 * t ** 2;
      return {
        opacity: Math.min(.88, t * 12, (1 - t) * 2),
        transform: `translate(-50%, -50%) translate(${px}px, ${py}px) rotate(${direction}rad) scale(${shrink + 1.45 * neck}, ${shrink - .4 * neck})`,
      };
    });
    drop.animate(frames, { duration, delay, fill: 'both' });
  }

  return () => {
    cancelled = true;
    delete host.dataset.rupturing;
    collapse.cancel();
    film?.cancel();
    overlay?.cancel();
    if (liquid) liquid.popped = -2000;
    remove();
  };
}

// Translation follows the finger more slowly than the change in shape.
// Their phases separate on release: the front flattens as the tail catches up.
function spring(decay: number, frequency: number) {
  let value = 0;
  let speed = 0;
  return {
    add(delta: number) { value = Math.max(-42, Math.min(42, value + delta)); },
    reset() { value = speed = 0; },
    get energy() { return Math.abs(value) + Math.abs(speed) / frequency; },
    step(dt: number) {
      // Exact underdamped response in seconds, independent of refresh rate.
      const e = Math.exp(-decay * dt);
      const c = e * Math.cos(frequency * dt);
      const s = e * Math.sin(frequency * dt) / frequency;
      const k = decay * decay + frequency * frequency;
      const next = (c + decay * s) * value + s * speed;
      speed = (c - decay * s) * speed - k * s * value;
      value = next;
      return value;
    },
  };
}

export function waterInertia(lens: HTMLElement) {
  const motion = window.matchMedia?.('(prefers-reduced-motion: reduce)');
  const massX = spring(10.5, 20);
  const massY = spring(10.5, 20);
  const tailX = spring(19, 21);
  const tailY = spring(19, 21);
  const axial = spring(16, 30);
  const diagonal = spring(16, 30);
  let frame: number | null = null;
  let last = 0;

  function reset() {
    if (frame !== null) window.cancelAnimationFrame(frame);
    frame = null;
    for (const mode of [massX, massY, axial, diagonal, tailX, tailY]) mode.reset();
    const gpu = liquidMotion.get(lens);
    if (gpu) Object.assign(gpu, { x: 0, y: 0, a: 0, b: 0, wakeX: 0, wakeY: 0 });
    for (const key of ['transform', '--water-pull', '--tail-angle', '--water-skew']) lens.style.removeProperty(key);
  }

  function tick(now: number) {
    frame = null;
    const dt = Math.max(0, now - last) / 1000;
    last = now;
    const x = massX.step(dt), y = massY.step(dt);
    const a = axial.step(dt), b = diagonal.step(dt);
    const tx = tailX.step(dt), ty = tailY.step(dt);
    const energy = massX.energy + massY.energy + axial.energy + diagonal.energy;
    if (motion?.matches || energy + tailX.energy + tailY.energy < .12) {
      reset();
      return;
    }

    const length = Math.hypot(x, y);
    const pull = Math.tanh(length / 21);
    const gpu = liquidMotion.get(lens);
    if (gpu) {
      // Coordinates in the shader point up. The stretch uses twice the
      // direction angle, so only its diagonal component changes sign.
      const massScale = pull / (length || 1);
      const distortion = Math.hypot(a, b);
      // Limit the shape separately from the lag of the mass. Both the
      // shader and the refraction map receive the same reduced stretch.
      const strainScale = .30 * Math.tanh(distortion / 19) / (distortion || 1);
      const tailLength = Math.hypot(tx, ty);
      const wakeScale = .20 * Math.tanh(tailLength / 19) / (tailLength || 1);
      gpu.x = x * massScale;
      gpu.y = -y * massScale;
      gpu.a = a * strainScale;
      gpu.b = -b * strainScale;
      gpu.wakeX = tx * wakeScale;
      gpu.wakeY = -ty * wakeScale;
      frame = window.requestAnimationFrame(tick);
      return;
    }
    const lag = 8 * pull / (length || 1);
    // The rounded nose leads. Draw a narrower lobe out of the trailing
    // corner. The inner water counter-rotates so the plus stays readable.
    const tail = (Math.atan2(y, x) - Math.PI / 4) * Math.min(1, pull * 2.6);
    lens.style.setProperty('--water-pull', String(pull));
    lens.style.setProperty('--tail-angle', `${tail}rad`);

    // Shear the inset towards the trailing side, including the rebound.
    lens.style.setProperty('--water-skew', `skew(${-x * lag * .035}rad,${-y * lag * .035}rad)`);

    // Stretch and squeeze are reciprocal, conserving the apparent area.
    const angle = Math.atan2(b, a) * .5;
    const stretch = 1 + .13 * Math.tanh(Math.hypot(a, b) / 19);
    lens.style.transform =
      `translate(${x * lag}px, ${y * lag}px) rotate(${angle}rad) scale(${stretch}, ${1 / stretch}) rotate(${-angle}rad)`;
    frame = window.requestAnimationFrame(tick);
  }

  function pull(dx: number, dy: number) {
    const distance = Math.hypot(dx, dy);
    if (motion?.matches || !distance) return;
    massX.add(-dx * .68);
    massY.add(-dy * .68);
    if (liquidMotion.has(lens)) {
      tailX.add(-dx * .72);
      tailY.add(-dy * .72);
    }
    // A stretch axis has no sign: dragging left and right both lengthen
    // the horizontal axis. Doubling the angle also handles diagonal turns.
    axial.add(.65 * (dx * dx - dy * dy) / distance);
    diagonal.add(.65 * 2 * dx * dy / distance);
    if (frame === null) {
      last = performance.now();
      frame = window.requestAnimationFrame(tick);
    }
  }

  return { pull, reset };
}

// Sample travelled distance, not pointer events. Short gaps sometimes leave
// two neighbouring beads; quick sweeps still have a bounded particle count.
export function waterTrail() {
  const beads = new Set<HTMLElement>();
  const reduced = window.matchMedia?.('(prefers-reduced-motion: reduce)');
  const gap = () => 7 + 34 * Math.random() ** 1.5;
  let remaining = gap();

  function move(x: number, y: number, dx: number, dy: number, diameter: number) {
    const length = Math.hypot(dx, dy);
    if (!length || reduced?.matches || !document.body.animate) return;
    const ux = dx / length, uy = dy / length;
    let offset = remaining;
    while (offset <= length && beads.size < 26) {
      const bead = document.createElement('span');
      bead.className = 'pos-water-bead';
      bead.setAttribute('aria-hidden', 'true');
      const size = 2 + Math.random() ** 1.45 * 4;
      const behind = offset - diameter * (.47 + Math.random() * .14);
      const cross = (Math.random() - .5) * diameter * .26;
      Object.assign(bead.style, {
        left: `${x + ux * behind - uy * cross}px`,
        top: `${y + uy * behind + ux * cross}px`,
        width: `${size}px`, height: `${size}px`,
      });
      document.body.append(bead);
      beads.add(bead);
      const remove = () => { bead.remove(); beads.delete(bead); };
      const drift = (Math.random() - .5) * 7;
      const fall = 3 + Math.random() * 8;
      bead.animate([
        { transform: 'scale(.45)', opacity: 0 },
        { transform: 'scale(1)', opacity: .95, offset: .12 },
        { transform: `translate(${drift * .7}px, ${fall * .24}px) scale(.8)`, opacity: .8, offset: .52 },
        { transform: `translate(${drift}px, ${fall}px) scale(.08)`, opacity: 0 },
      ], 370 + Math.random() * 360).finished.then(remove, remove);
      offset += gap();
    }
    remaining = offset > length ? offset - length : gap();
  }
  function clear() {
    for (const bead of beads) bead.remove();
    beads.clear();
  }
  return { move, clear };
}
