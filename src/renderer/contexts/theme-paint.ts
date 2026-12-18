import { measureWave, THEME_WAVE_MS, waveArrival, wavePath, waveTiming, type WaveRect } from '../../../../shared/utils/theme-wave'

type Layer = {
  name: string
  wave: ReturnType<typeof measureWave>
  delay: number
  duration: number
  small?: boolean
}

// Measure the glass first so every button follows its own bar's wave. Keep
// the FAB in the base: WebView2 otherwise exposes its rotated shadow bounds.
const workspaceGroups = [
  ['.pos-utility-glass, .pos-orders-tab-host .order-tab-strip, .pos-nav-glass', 'bar', 3],
  ['.order-card-glass, .table-workspace-card, [data-appointment-card]', 'row', 16],
  ['.pip-stage[data-orders-empty] > [data-empty-orders-pip]', 'pip', 1],
  ['.pos-utility-glass button', 'control', 6],
  ['.pos-orders-tab-host .order-tab', 'control', 10],
  ['.pos-nav-control', 'control', 20],
] as const

// Keep the two halves of a pour aligned, varying the shape on each toggle.
let pour = 0
const phaseFor = (index: number) => ((pour + index) * 2.39996323) % (2 * Math.PI)

function workspaceLayers(root: Layer['wave'], width: number, height: number, layers: Layer[], targets: HTMLElement[]) {
  const bounds = new Map<Element, DOMRect>()
  const bars = new Map<Element, { rect: DOMRect; layer: Layer }>()
  for (const [selector, kind, limit] of workspaceGroups) {
    let count = 0
    for (const el of document.querySelectorAll<HTMLElement>(selector)) {
      const r = el.getBoundingClientRect()
      if (!r.width || !r.height || r.top < 0 || r.left < 0 || r.right > width || r.bottom > height) continue
      // A named snapshot escapes its scrolling clip. Leave partially visible
      // rows, keys and Pip's entrance and exit with their original container.
      const scroller = el.closest('.touch-scroll, .order-tab-strip, [data-navigation-module-scroll], .table-workspace-scroll, [data-appointment-scroll], .pip-stage')
      if (scroller && scroller !== el) {
        if (!bounds.has(scroller)) bounds.set(scroller, scroller.getBoundingClientRect())
        const clip = bounds.get(scroller)!
        if (r.top < clip.top - 1 || r.bottom > clip.bottom + 1 || r.left < clip.left - 1 || r.right > clip.right + 1) continue
      }
      // Pip's picture is decorative. Only the stage knows if it is leaving.
      const owner = kind === 'pip' ? el.parentElement : el
      if (owner?.closest('[hidden], [aria-hidden="true"]') || el.checkVisibility?.({ visibilityProperty: true, opacityProperty: true }) === false) continue

      const x = r.left + r.width / 2
      const y = r.top + r.height / 2
      const small = kind === 'control'
      let delay: number, duration: number
      if (small) {
        const parent = el.closest('.pos-utility-glass, .order-tab-strip, .pos-nav-glass')
        const bar = parent && bars.get(parent)
        // Match the contrast change under the icon, even on a very tall rail.
        const center = bar
          ? bar.layer.delay + bar.layer.duration * waveArrival(bar.layer.wave, x - bar.rect.left, y - bar.rect.top)
          : THEME_WAVE_MS * waveArrival(root, x, y)
        duration = 210
        delay = Math.max(0, Math.round(center - duration / 2))
      } else {
        // The background wets the rim first. Give the colour longer to cross
        // the glass, even if the last bar finishes after the background.
        const hit = THEME_WAVE_MS * waveArrival(root, r.right, r.top)
        const center = THEME_WAVE_MS * waveArrival(root, x, y)
        const exit = THEME_WAVE_MS * waveArrival(root, r.left, r.bottom)
        const minimum = kind === 'pip' ? 780 : kind === 'row' ? 1080 : 720
        duration = Math.max(minimum, Math.round(exit - hit + 240))
        const stagger = kind === 'row' ? 240 * y / height : 0
        delay = Math.round(Math.max(hit + 180, center + 250 - duration / 2) + stagger)
      }
      const wave = measureWave(r.width, r.height, r.width, 0, [], phaseFor(targets.length + 1))
      // A snapshot includes the shadow outside its border box. Let the wave
      // clear it too, or a diagonal sliver of the old shadow can linger.
      const bleed = kind === 'bar' ? 44 : kind === 'row' ? 24 : 0
      wave.min -= bleed
      wave.max += bleed
      wave.start -= bleed
      wave.end += bleed
      const layer = { name: 'pos-paint-work-' + targets.length, wave, delay, duration, small }
      if (kind === 'bar') bars.set(el, { rect: r, layer })
      layers.push(layer)
      targets.push(el)
      if (++count === limit) break
    }
  }
}

// Text stays with its backing surface for contrast, even halfway through a pour.
function measureLayers(origin?: HTMLElement) {
  const { innerWidth: width, innerHeight: height } = window
  const source = (origin ?? document.querySelector('[data-utility-rail-theme]'))?.getBoundingClientRect()
  const x = source ? source.left + source.width / 2 : width
  const y = source ? source.top + source.height / 2 : 0
  const visible = (r: WaveRect) => r.width > 0 && r.height > 0 &&
    r.left < width && r.top < height && r.left + r.width > 0 && r.top + r.height > 0
  const panel = document.querySelector<HTMLElement>('.pin-wizard, .pos-login-card')
  const box = panel?.getBoundingClientRect()
  const surfaces = Array.from(document.querySelectorAll('.liquid-glass-modal-shell'))
    .slice(0, 4).map(el => el.getBoundingClientRect()).filter(visible)
  if (box && visible(box)) surfaces.push(box)
  const workspace = !surfaces.length && document.querySelector('.pos-workspace')
  if (workspace) {
    pour++
    for (const el of document.querySelectorAll('.pos-workspace-panel, .pos-orders-tab-host, .pos-nav-rail, .pos-utility-rail')) {
      const rect = el.getBoundingClientRect()
      if (visible(rect)) surfaces.push(rect)
    }
  }
  const root = measureWave(width, height, x, y, surfaces, workspace ? phaseFor(0) : 0)
  const layers: Layer[] = [{ name: 'root', wave: root, delay: 0, duration: THEME_WAVE_MS }]
  const targets: HTMLElement[] = []
  if (panel && box && visible(box)) {
    const controls = Array.from(panel.querySelectorAll<HTMLElement>(
      '.pin-slots > span, .pos-pin-dot, button'
    )).map(el => ({ el, rect: el.getBoundingClientRect() })).filter(({ rect }) => visible(rect))
    const local = controls.map(({ rect }) => ({
      left: rect.left - box.left, top: rect.top - box.top, width: rect.width, height: rect.height,
    }))
    const timing = waveTiming(root, box, true, THEME_WAVE_MS)
    const wave = measureWave(box.width, box.height, box.width, 0, local)
    targets.push(panel)
    layers.push({ name: 'pos-paint-panel', wave, ...timing })
    controls.forEach(({ el }, index) => {
      const r = local[index]
      const { delay, duration } = waveTiming(wave, r, false, timing.duration)
      targets.push(el)
      layers.push({
        name: 'pos-paint-control-' + index,
        wave: measureWave(r.width, r.height, r.width, 0, []),
        delay: timing.delay + delay, duration, small: true,
      })
    })
  }
  if (workspace) workspaceLayers(root, width, height, layers, targets)
  return { layers, targets, workspace: !!workspace && targets.length > 0 }
}

function animateLayer({ name, wave, delay, duration, small }: Layer) {
  const count = small ? 8 : name.startsWith('pos-paint-work-') ? 16 : 32
  const frames = (reverse: boolean) => Array.from({ length: count + 1 }, (_, i) => ({
    clipPath: `path('${wavePath(wave, i / count, reverse, small ? 12 : 48)}')`,
  }))
  const options = { duration, delay, fill: 'both' as const }
  const root = document.documentElement
  root.animate(frames(false), { ...options, pseudoElement: `::view-transition-new(${name})` })
  if (name !== 'root') {
    root.animate(frames(true), { ...options, pseudoElement: `::view-transition-old(${name})` })
  }
}

let stopPaint: (() => void) | undefined

export function cancelThemePaint() {
  stopPaint?.()
}

export function paintTheme(origin: HTMLElement | undefined, commit: () => void) {
  cancelThemePaint()
  const { layers, targets, workspace } = measureLayers(origin)
  const root = document.documentElement
  const names = targets.map(el => el.style.viewTransitionName)
  const controller = new AbortController()
  function cleanup() {
    if (controller.signal.aborted) return
    controller.abort()
    root.removeAttribute('data-pos-paint')
    targets.forEach((el, i) => { el.style.viewTransitionName = names[i] })
    stopPaint = undefined
  }
  root.setAttribute('data-pos-paint', workspace ? 'workspace' : '')
  targets.forEach((el, i) => { el.style.viewTransitionName = layers[i + 1].name })
  try {
    const transition = document.startViewTransition(commit)
    // A tap or keystroke must never wait for the decorative animation.
    stopPaint = () => {
      transition.skipTransition?.()
      cleanup()
    }
    for (const event of ['pointerdown', 'keydown', 'wheel', 'resize']) {
      window.addEventListener(event, stopPaint, { signal: controller.signal, capture: true, passive: true })
    }
    transition.ready.then(() => {
      if (controller.signal.aborted) return
      layers.forEach(animateLayer)
    }).catch(cleanup)
    transition.finished?.then(cleanup, cleanup)
  } catch {
    // Older WebViews can expose the API but reject a transition at startup.
    cleanup()
    commit()
  }
}
