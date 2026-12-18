import React from 'react'
import { render } from '@testing-library/react'
import { expect, it, vi } from 'vitest'
import { WaterDrop } from '../WaterDrop'

it('moves the inset with the same contour and stops both surfaces together', () => {
  const cancel = vi.fn()
  const animate = vi.fn((_frames: Keyframe[], _options: KeyframeAnimationOptions) => ({ cancel }))
  const original = Object.getOwnPropertyDescriptor(Element.prototype, 'animate')
  Object.defineProperty(Element.prototype, 'animate', { configurable: true, value: animate })
  vi.stubGlobal('matchMedia', () => ({ matches: false }))
  try {
    const { container, rerender, unmount } = render(<WaterDrop animated withPlus />)
    expect(container.querySelector('.pos-fab__drop .pos-fab__plus path')).toBeTruthy()
    expect(animate).toHaveBeenCalledTimes(2)
    const [[body, bodyTiming], [plus, plusTiming]] = animate.mock.calls
    expect(plusTiming).toEqual(bodyTiming)
    const timing = (frames: Keyframe[]) => frames.map(({ offset, easing }) => [offset, easing])
    expect(timing(plus)).toEqual(timing(body))
    expect(new Set(plus.map(frame => frame.d)).size).toBeGreaterThan(3)
    expect(plus[0].d).toBe(plus[plus.length - 1].d)
    expect(body[0].borderRadius).toBe(body[body.length - 1].borderRadius)
    rerender(<WaterDrop animated={false} withPlus />)
    expect(cancel).toHaveBeenCalledTimes(2)
    expect(animate).toHaveBeenCalledTimes(2)
    rerender(<WaterDrop animated={false} withPlus={false} />)
    expect(container.querySelector('.pos-fab__plus')).toBeNull()
    unmount()
  } finally {
    vi.unstubAllGlobals()
    if (original) Object.defineProperty(Element.prototype, 'animate', original)
    else Reflect.deleteProperty(Element.prototype, 'animate')
  }
})
