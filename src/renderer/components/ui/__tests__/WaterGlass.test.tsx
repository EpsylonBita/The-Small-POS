import React from 'react'
import { act, cleanup, render } from '@testing-library/react'
import { afterEach, expect, it, vi } from 'vitest'
import { WaterGlass } from '../WaterGlass'
import { liquidMotion, waterInertia } from '../water-motion'
import { renderLiquid } from '../water-renderer'

vi.mock('../water-renderer', () => ({ renderLiquid: vi.fn() }))

afterEach(() => {
  cleanup()
  vi.resetAllMocks()
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

function setupMedia(matches = false) {
  const media = Object.assign(new EventTarget(), { matches })
  vi.stubGlobal('WebGL2RenderingContext', class {})
  vi.stubGlobal('matchMedia', () => media)
  return media
}

it('keeps the previous drop until first draw and restores it after loss or disable', () => {
  setupMedia()
  const stop = vi.fn()
  vi.mocked(renderLiquid).mockReturnValue(stop)
  const view = (enabled: boolean) => <WaterGlass enabled={enabled}>previous</WaterGlass>
  const { container, rerender } = render(view(true))
  const [canvas, active] = vi.mocked(renderLiquid).mock.calls[0]
  expect(container.textContent).toBe('previous')
  expect(canvas.dataset.ready).toBe('false')
  act(() => active(true))
  expect(canvas.dataset.ready).toBe('true')
  expect(container.textContent).toBe('')
  act(() => active(false))
  expect(container.textContent).toBe('previous')
  rerender(view(false))
  expect(stop).toHaveBeenCalledOnce()
  expect(container.querySelector('canvas')).toBeNull()
  rerender(view(true))
  expect(container.textContent).toBe('previous')
})

it('respects accessibility changes and retains the drop when WebGL throws', () => {
  const media = setupMedia(true)
  vi.mocked(renderLiquid).mockImplementation(() => { throw new Error('unavailable') })
  const { container } = render(<WaterGlass enabled>previous</WaterGlass>)
  expect(renderLiquid).not.toHaveBeenCalled()
  media.matches = false
  act(() => { media.dispatchEvent(new Event('change')) })
  expect(renderLiquid).toHaveBeenCalledOnce()
  expect(container.textContent).toBe('previous')
})

it('applies the pull once in shader coordinates and relaxes the wake on release', () => {
  setupMedia()
  const lens = document.createElement('span')
  const state = { x: 0, y: 0, a: 0, b: 0, wakeX: 0, wakeY: 0, tapX: 0, tapY: 0, popped: -2000 }
  liquidMotion.set(lens, state)
  const frame = vi.fn<typeof requestAnimationFrame>().mockReturnValue(1)
  vi.stubGlobal('requestAnimationFrame', frame)
  vi.spyOn(performance, 'now').mockReturnValue(0)
  const step = (time: number) => frame.mock.calls.at(-1)![0](time)
  waterInertia(lens).pull(600, 300)
  step(1)
  expect(state.x).toBeLessThan(0)
  expect(state.y).toBeGreaterThan(0)
  expect(state.b).toBeLessThan(0)
  expect(Math.hypot(state.a, state.b)).toBeLessThanOrEqual(.30)
  expect(Math.hypot(state.wakeX, state.wakeY)).toBeLessThanOrEqual(.20)
  expect(lens.style.transform).toBe('')
  step(130)
  expect(state.wakeX).toBeGreaterThan(0)
  step(300)
  expect(Math.hypot(state.a, state.b, state.wakeX, state.wakeY)).toBeLessThan(.01)
  step(1200)
  expect(state).toMatchObject({ x: 0, y: 0, a: 0, b: 0, wakeX: 0, wakeY: 0 })
})

it('magnifies the centre and reflects the surroundings across the inner rim only when active', () => {
  setupMedia()
  vi.stubGlobal('CSS', { supports: () => true })
  const pixels = new Uint8ClampedArray(128 * 128 * 4)
  const context = {
    createImageData: () => ({ data: pixels }),
    putImageData: vi.fn(),
  }
  vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue(context as unknown as CanvasRenderingContext2D)
  vi.spyOn(HTMLCanvasElement.prototype, 'toDataURL').mockReturnValue('data:image/png;base64,AA==')
  const { container } = render(<WaterGlass enabled>previous</WaterGlass>)
  const [, active] = vi.mocked(renderLiquid).mock.calls[0]
  const core = () => container.querySelector('.pos-fab__refraction')
  expect(core()).toBeNull()
  act(() => active(true))
  expect(core()).not.toBeNull()
  expect(container.querySelector('svg')?.getAttribute('width')).not.toBe('0')
  const at = (x: number, y: number, channel: number) => pixels[(128 * y + x) * 4 + channel]
  expect(at(32, 64, 0)).toBeGreaterThan(128)
  expect(at(96, 64, 0)).toBeLessThan(128)
  expect(at(64, 32, 1)).toBeGreaterThan(128)
  expect(at(64, 96, 1)).toBeLessThan(128)
  // At the rim the sampled pixel comes from beyond the opposite side
  // of the 92px launcher, while the centre stays nearly stationary.
  const scale = Number(container.querySelector('feDisplacementMap')?.getAttribute('scale'))
  const width = (element: string) => parseFloat(container.querySelector(element)!.getAttribute('width')!) / 100
  const diameter = 92 * width('svg') * width('feImage')
  const sample = (index: number, value: number) => (index + .5 - 64) * diameter / 128 + (value / 255 - .5) * scale
  const sampledX = (x: number) => sample(x, at(x, 64, 0))
  expect(Math.abs(sampledX(64))).toBeLessThan(2)
  expect(sampledX(11)).toBeGreaterThan(46)
  expect(sampledX(116)).toBeLessThan(-46)
  // The lower edge of the orders panel can sit 37px below the centre.
  // Its reflection must span several samples, even on a 1x display.
  const nearCorner = Array.from({ length: 64 }, (_, y) => sample(y, at(64, y, 1)))
  expect(nearCorner.filter(y => Math.abs(y - 37) < 4).length * diameter / 128).toBeGreaterThan(1.5)
  expect(at(0, 0, 0)).toBe(128)
  expect(at(127, 127, 1)).toBe(128)
  act(() => active(false))
  expect(core()).toBeNull()
  expect(container.textContent).toBe('previous')
})
