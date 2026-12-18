import { afterEach, expect, it, vi } from 'vitest'
import * as waves from '../../../../../shared/utils/theme-wave'
import { measureWave, THEME_WAVE_MS, waveArrival, wavePath, waveTiming } from '../../../../../shared/utils/theme-wave'
import { cancelThemePaint, paintTheme } from '../theme-paint'

afterEach(() => {
  cancelThemePaint()
  document.body.replaceChildren()
  vi.restoreAllMocks()
  Reflect.deleteProperty(document, 'startViewTransition')
  Reflect.deleteProperty(document.documentElement, 'animate')
})

it.each([[1280, 800], [390, 844], [768, 1024], [1920, 1080]])(
  'sweeps across a %i by %i viewport and bends around measured surfaces', (width, height) => {
    const rect = { left: width * .25, top: height * .25, width: width / 2, height: height / 2 }
    const clear = measureWave(width, height, width - 40, 40, [])
    const wave = measureWave(width, height, width - 40, 40, [rect])
    expect(waveArrival(wave, width, 0)).toBeLessThan(.02)
    expect(waveArrival(wave, 0, height)).toBeGreaterThan(.98)
    expect(wavePath(wave, .5)).not.toBe(wavePath(clear, .5))
    expect(wavePath(wave, 0)).toBe(wavePath(clear, 0))
    expect(wavePath(wave, 1)).toBe(wavePath(clear, 1))
    for (const t of [0, .25, .5, .75, 1]) {
      const path = wavePath(wave, t)
      expect(path).not.toMatch(/Infinity|NaN/)
      expect(path.match(/C/g)).toHaveLength(48)
      expect(path.split('L')[1]).toBe(wavePath(wave, t, true).split('L')[1])
    }
    const timing = waveTiming(wave, rect, true, THEME_WAVE_MS)
    expect(timing.delay).toBeGreaterThan(waveArrival(wave, width * .71, height * .29) * THEME_WAVE_MS)
  }
)

it('paints a panel and each control separately in contact order, then releases the layers on input', async () => {
  document.body.innerHTML = '<form class="pin-wizard"><div class="pin-slots"><span></span><span></span></div><button></button></form>'
  const elements = document.querySelectorAll<HTMLElement>('form, span, button')
  const rects = [[200, 160, 470, 410], [260, 330, 56, 64], [550, 330, 56, 64], [260, 450, 356, 50]]
  elements.forEach((element, i) => {
    vi.spyOn(element, 'getBoundingClientRect').mockReturnValue(new DOMRect(...rects[i]))
  })
  const skipTransition = vi.fn()
  const animate = vi.fn()
  const commit = vi.fn()
  const start = (callback: () => void) => {
    callback()
    return { ready: Promise.resolve(), skipTransition, finished: new Promise(() => {}) }
  }
  Object.defineProperty(document, 'startViewTransition', { configurable: true, value: start })
  Object.defineProperty(document.documentElement, 'animate', { configurable: true, value: animate })
  paintTheme(undefined, commit)
  await Promise.resolve()
  expect(commit).toHaveBeenCalledOnce()
  const layers = animate.mock.calls.map(([, options]) => options)
  expect(layers).toHaveLength(9)
  const delay = (name: string) => layers.find(layer => layer.pseudoElement === '::view-transition-new(pos-paint-' + name + ')').delay
  expect(delay('control-1')).toBeLessThan(delay('control-0'))
  expect(delay('panel')).toBeLessThan(delay('control-1'))
  expect(delay('panel')).toBeLessThan(delay('control-2'))
  window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Backspace' }))
  expect(skipTransition).toHaveBeenCalledOnce()
  expect(document.documentElement).not.toHaveAttribute('data-pos-paint')
  for (const el of elements) expect(el.style.viewTransitionName).toBeFalsy()
})

function mockWorkspace() {
  document.body.innerHTML = `
    <main class="pos-workspace">
      <button class="pos-nav-control"></button>
      <div class="pos-orders-tab-host"><div class="order-tab-strip">
        <button class="order-tab"></button><button class="order-tab"></button>
      </div></div>
      <div class="touch-scroll">
        <div class="order-card-glass"></div><div class="order-card-glass"></div>
        <div class="order-card-glass"></div><div class="order-card-glass"></div>
      </div>
    </main>
    <div class="pos-utility-glass"><button data-utility-rail-theme></button></div>
    <div class="pos-fab-halo"><button class="pos-fab">+</button></div>
  `
  const nodes = document.querySelectorAll<HTMLElement>('.pos-nav-control, .order-tab-strip, .order-tab, .touch-scroll, .order-card-glass, [data-utility-rail-theme], .pos-fab-halo')
  const rects = [[10, 80, 52, 52], [140, 100, 500, 54], [144, 102, 240, 48], [396, 102, 240, 48],
    [100, 180, 800, 330], [100, 158, 800, 84], [100, 258, 800, 84], [100, 358, 800, 84], [100, 560, 800, 84],
    [930, 430, 54, 54], [910, 600, 84, 84]]
  nodes.forEach((node, i) => {
    vi.spyOn(node, 'getBoundingClientRect').mockReturnValue(new DOMRect(...rects[i]))
  })
  const skipTransition = vi.fn()
  const animate = vi.fn()
  const start = (callback: () => void) => {
    callback()
    return { ready: Promise.resolve(), skipTransition, finished: new Promise(() => {}) }
  }
  Object.defineProperty(document, 'startViewTransition', { configurable: true, value: start })
  Object.defineProperty(document.documentElement, 'animate', { configurable: true, value: animate })
  return { nodes, skipTransition, animate }
}

it('paints visible workspace controls and rows individually, leaving clipped rows with the shell', async () => {
  const { nodes, animate } = mockWorkspace()
  const targets = [0, 1, 2, 3, 6, 7, 9].map(i => nodes[i])
  paintTheme(undefined, vi.fn())
  await Promise.resolve()
  expect(document.documentElement).toHaveAttribute('data-pos-paint', 'workspace')
  expect(animate).toHaveBeenCalledTimes(1 + 2 * targets.length)
  expect(animate.mock.calls[0][0][0].clipPath).toContain('path(')
  expect(new Set(targets.map(el => el.style.viewTransitionName)).size).toBe(targets.length)
  for (const i of [4, 5, 8, 10]) expect(nodes[i].style.viewTransitionName).toBeFalsy()
  expect(document.querySelector<HTMLElement>('.pos-fab')?.style.viewTransitionName).toBeFalsy()
  const delay = (i: number) => {
    const name = nodes[i].style.viewTransitionName
    return animate.mock.calls.find(([, opts]) => opts.pseudoElement === '::view-transition-new(' + name + ')')![1].delay
  }
  const middle = (i: number) => {
    const name = nodes[i].style.viewTransitionName
    const frames = animate.mock.calls.find(([, opts]) => opts.pseudoElement === '::view-transition-new(' + name + ')')![0]
    return frames[frames.length >> 1].clipPath
  }
  expect(middle(6)).not.toBe(middle(7))
  expect(delay(6)).toBeLessThan(delay(7))
  expect(delay(3)).toBeLessThan(delay(2))
  expect(delay(1)).toBeLessThan(delay(3))
  expect(animate.mock.calls[0][1].duration).toBe(THEME_WAVE_MS)
})

it('skips stale workspace frames on a fast retoggle, then restores original names on input', async () => {
  const { nodes, skipTransition, animate } = mockWorkspace()
  nodes[7].style.viewTransitionName = 'original-row'
  paintTheme(undefined, vi.fn())
  paintTheme(undefined, vi.fn())
  await Promise.resolve()
  expect(skipTransition).toHaveBeenCalledOnce()
  expect(animate).toHaveBeenCalledTimes(15)
  window.dispatchEvent(new Event('pointerdown'))
  expect(skipTransition).toHaveBeenCalledTimes(2)
  expect(document.documentElement).not.toHaveAttribute('data-pos-paint')
  expect(nodes[7].style.viewTransitionName).toBe('original-row')
  expect(nodes[6].style.viewTransitionName).toBeFalsy()
})

it('varies the wave on the same surface across two successive pours', async () => {
  const { nodes, animate } = mockWorkspace()
  const capture = async () => {
    animate.mockClear()
    paintTheme(undefined, vi.fn())
    await Promise.resolve()
    const name = nodes[6].style.viewTransitionName
    const frames = animate.mock.calls.find(([, opts]) => opts.pseudoElement === '::view-transition-new(' + name + ')')![0]
    return frames[frames.length >> 1].clipPath
  }
  const first = await capture()
  expect(await capture()).not.toBe(first)
})

it('lets the main wave pass first on all three bars, rows and the visible Pip picture', async () => {
  const measure = vi.spyOn(waves, 'measureWave')
  const { nodes, animate } = mockWorkspace()
  const nav = nodes[0].parentElement!
  nav.insertAdjacentHTML('beforeend', `
    <aside class="pos-nav-glass"></aside>
    <div class="pip-stage" data-orders-empty>
      <picture aria-hidden="true" data-empty-orders-pip><img /></picture>
    </div>
    <div class="pip-stage" aria-hidden="true">
      <picture aria-hidden="true" data-empty-orders-pip></picture>
    </div>
  `)
  const rail = nav.querySelector<HTMLElement>('.pos-nav-glass')!
  const utility = nodes[9].parentElement!
  const stage = nav.querySelector<HTMLElement>('[data-orders-empty]')!
  const [pip, leaving] = nav.querySelectorAll<HTMLElement>('picture')
  rail.append(nodes[0])
  vi.spyOn(rail, 'getBoundingClientRect').mockReturnValue(new DOMRect(6, 60, 76, 650))
  vi.spyOn(utility, 'getBoundingClientRect').mockReturnValue(new DOMRect(922, 300, 70, 200))
  vi.spyOn(stage, 'getBoundingClientRect').mockReturnValue(new DOMRect(100, 200, 800, 500))
  for (const actor of [pip, leaving]) {
    vi.spyOn(actor, 'getBoundingClientRect').mockReturnValue(new DOMRect(400, 440, 200, 200))
  }
  paintTheme(undefined, vi.fn())
  await Promise.resolve()
  expect(leaving.style.viewTransitionName).toBeFalsy()
  expect(pip.querySelector('img')!.style.viewTransitionName).toBeFalsy()
  for (const surface of [rail, utility, nodes[1], nodes[6], pip]) {
    const name = surface.style.viewTransitionName
    expect(name).toMatch(/^pos-paint-work-/)
    const { delay, duration } = animate.mock.calls.find(([, o]) => o.pseudoElement === '::view-transition-new(' + name + ')')![1]
    expect(duration).toBeGreaterThanOrEqual(720)
    // Compare each surface against the root's actual leading edge for this pour.
    const { top, right } = surface.getBoundingClientRect()
    const root = measure.mock.results[0].value
    expect(delay).toBeGreaterThan(THEME_WAVE_MS * waveArrival(root, right, top))
  }
})
