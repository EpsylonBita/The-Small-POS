import { afterEach, expect, it, vi } from 'vitest'
import { burstWater, liquidMotion, waterInertia, waterTrail } from '../water-motion'

afterEach(() => {
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
  document.body.replaceChildren()
})

it('trails the direction of a drag, preserves area and rebounds without moving the anchor', () => {
  const lens = document.createElement('span')
  vi.stubGlobal('matchMedia', () => ({ matches: false }))
  const tick = vi.fn<typeof requestAnimationFrame>().mockReturnValue(1)
  vi.stubGlobal('requestAnimationFrame', tick)
  vi.spyOn(performance, 'now').mockReturnValue(0)
  const spring = waterInertia(lens)
  const step = (time: number) => tick.mock.calls.at(-1)![0](time)
  const values = () => {
    const [, x, sx, sy] = lens.style.transform.match(/translate\(([-\d.]+)px, .+?scale\(([\d.]+), ([\d.]+)\)/)!.map(Number)
    expect(sx * sy).toBeCloseTo(1)
    expect(Number(lens.style.getPropertyValue('--water-pull'))).toBeGreaterThan(0)
    return x
  }
  spring.pull(0, 0)
  expect(tick).not.toHaveBeenCalled()
  const skew = () => parseFloat(lens.style.getPropertyValue('--water-skew').slice(5))
  spring.pull(20, 0)
  step(1)
  expect(values()).toBeLessThan(0)
  expect(skew()).toBeGreaterThan(.05)
  spring.pull(-45, 0)
  step(16)
  expect(values()).toBeGreaterThan(0)
  expect(skew()).toBeLessThan(-.05)
  step(127)
  expect(skew()).toBeGreaterThan(0)
  expect(values()).toBeLessThan(0)
  step(900)
  expect(lens.style.getPropertyValue('--water-skew')).toBe('')
  expect(lens.style.transform).toBe('')
})

it('removes the spray after a tap, even if the caller unmounts the launcher', async () => {
  const host = document.createElement('div')
  const animate = vi.fn(() => ({ finished: Promise.resolve() }))
  vi.stubGlobal('matchMedia', () => ({ matches: false }))
  const original = Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'animate')
  Object.defineProperty(HTMLElement.prototype, 'animate', { configurable: true, value: animate })
  try {
    vi.spyOn(host, 'getBoundingClientRect').mockReturnValue(new DOMRect(12, 19, 92, 92))
    document.body.append(host)
    burstWater(host, new MouseEvent('click'))
    host.remove()
    const spray = document.querySelector('.pos-water-splash')!
    expect(spray.getAttribute('aria-hidden')).toBe('true')
    expect(spray.children.length).toBeGreaterThan(1)
    await Promise.resolve()
    expect(spray.isConnected).toBe(false)
  } finally {
    if (original) Object.defineProperty(HTMLElement.prototype, 'animate', original)
    else Reflect.deleteProperty(HTMLElement.prototype, 'animate')
  }
})

it('opens the film at the tap, leaving the last sliver and fine spray on the opposite side', () => {
  vi.stubGlobal('matchMedia', () => ({ matches: false }))
  const original = Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'animate')
  const animate = vi.fn(() => ({ finished: Promise.resolve(), cancel: vi.fn() }))
  Object.defineProperty(HTMLElement.prototype, 'animate', { configurable: true, value: animate })
  try {
    const host = document.createElement('div')
    const lens = document.createElement('span')
    lens.className = 'pos-fab__lens'
    host.append(lens)
    vi.spyOn(host, 'getBoundingClientRect').mockReturnValue(new DOMRect(12, 19, 92, 92))
    const state = { x: 0, y: 0, a: 0, b: 0, wakeX: 0, wakeY: 0, tapX: 0, tapY: 0, popped: -2000 }
    liquidMotion.set(lens, state)
    for (const side of [-1, 1]) {
      const cancel = burstWater(host, new MouseEvent('click', {
        detail: 1, clientX: 58 + 23 * side, clientY: 65,
      }))
      expect(state.tapX).toBeCloseTo(side / 2)
      expect(state.tapY).toBeCloseTo(0)
      expect(state.popped).toBeGreaterThanOrEqual(0)
      const lip = document.querySelector<HTMLElement>('.pos-water-lip')!
      expect(Math.sin(parseFloat(lip.style.rotate))).toBeCloseTo(-side)
      const beads = document.querySelectorAll<HTMLElement>('.pos-water-splash i')
      const sizes = Array.from(beads, bead => parseFloat(bead.style.width))
      expect(new Set(sizes).size).toBeGreaterThan(3)
      expect(Math.max(...sizes)).toBeLessThan(5)
      cancel?.()
      expect(state.popped).toBeLessThan(0)
      expect(host).not.toHaveAttribute('data-rupturing')
      expect(lip.isConnected).toBe(false)
    }
  } finally {
    if (original) Object.defineProperty(HTMLElement.prototype, 'animate', original)
    else Reflect.deleteProperty(HTMLElement.prototype, 'animate')
  }
})

it('skips both motion effects with reduced motion', () => {
  vi.stubGlobal('matchMedia', () => ({ matches: true }))
  const frame = vi.fn()
  vi.stubGlobal('requestAnimationFrame', frame)
  const host = document.createElement('div')
  host.animate = vi.fn()
  vi.spyOn(host, 'getBoundingClientRect').mockReturnValue(new DOMRect(0, 0, 92, 92))
  waterInertia(host).pull(50, 10)
  burstWater(host, new MouseEvent('click'))
  waterTrail().move(120, 100, 140, 100, 92)
  expect(document.querySelector('.pos-water-bead')).toBeNull()
  expect(frame).not.toHaveBeenCalled()
  expect(host.animate).not.toHaveBeenCalled()
  expect(document.querySelector('.pos-water-splash')).toBeNull()
})

it('sheds irregular beads only on movement, bounds the trail and clears it on finish', async () => {
  const original = Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'animate')
  const animate = vi.fn(() => ({ finished: Promise.resolve() }))
  Object.defineProperty(HTMLElement.prototype, 'animate', { configurable: true, value: animate })
  vi.stubGlobal('matchMedia', () => ({ matches: false }))
  try {
    const random = vi.spyOn(Math, 'random').mockReturnValue(.6)
    random.mockReturnValueOnce(.2).mockReturnValueOnce(.1)
    const trail = waterTrail()
    const beads = () => document.querySelectorAll<HTMLElement>('.pos-water-bead')
    trail.move(120, 150, 0, 0, 92)
    expect(beads()).toHaveLength(0)
    trail.move(120, 150, 150, 0, 92)
    expect(beads().length).toBeGreaterThan(1)
    expect(beads()[0].style.width).not.toBe(beads()[1].style.width)
    expect(beads()[0]).toHaveAttribute('aria-hidden', 'true')
    trail.move(270, 150, 2000, 0, 92)
    expect(beads().length).toBeLessThanOrEqual(26)
    await Promise.resolve()
    expect(beads()).toHaveLength(0)
    trail.move(270, 150, -150, 0, 92)
    expect(beads().length).toBeGreaterThan(1)
    trail.clear()
    expect(beads()).toHaveLength(0)
  } finally {
    if (original) Object.defineProperty(HTMLElement.prototype, 'animate', original)
    else Reflect.deleteProperty(HTMLElement.prototype, 'animate')
  }
})
