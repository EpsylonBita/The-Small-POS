import React from 'react'
import { act, cleanup, render } from '@testing-library/react'
import { afterEach, expect, it, vi } from 'vitest'

const theme = vi.hoisted(() => ({ resolvedTheme: 'dark' }))
vi.mock('../../contexts/theme-context', () => ({ useTheme: () => theme }))
vi.mock('framer-motion', () => ({
  motion: { div: ({ animate, className, style }: {
    animate: { transform: string[] }
    className: string
    style: React.CSSProperties
  }) => <div className={className} style={style} data-orb={animate.transform[0]} /> },
}))

// AnimatedBackground holds the same MediaQueryList for the life of the module.
const media = Object.assign(new EventTarget(), { matches: false })

afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

it.each(['light', 'dark'])('keeps the six soft circular login lights in %s mode', async (mode) => {
  theme.resolvedTheme = mode
  media.matches = false
  vi.stubGlobal('matchMedia', () => media)
  vi.spyOn(document, 'hidden', 'get').mockReturnValue(false)
  const { default: AnimatedBackground } = await import('../AnimatedBackground')
  const { container } = render(<AnimatedBackground />)
  const lights = container.querySelectorAll<HTMLElement>('[data-orb]')
  expect(lights).toHaveLength(6)
  lights.forEach((light) => {
    expect(light.classList.contains('rounded-full')).toBe(true)
    expect(light.className).toMatch(/\bblur-\[\d+px\]/)
    expect(light.style.background).toContain('radial-gradient')
  })
})

it('stops login animations while hidden or reduced motion is on, including live changes', async () => {
  media.matches = false
  vi.stubGlobal('matchMedia', () => media)
  const hidden = vi.spyOn(document, 'hidden', 'get').mockReturnValue(false)
  const { default: AnimatedBackground } = await import('../AnimatedBackground')
  const { container, unmount } = render(<AnimatedBackground />)
  const count = () => container.querySelectorAll('[data-orb]').length
  expect(count()).toBe(6)

  hidden.mockReturnValue(true)
  act(() => { document.dispatchEvent(new Event('visibilitychange')) })
  expect(count()).toBe(0)
  media.matches = true
  hidden.mockReturnValue(false)
  act(() => { document.dispatchEvent(new Event('visibilitychange')) })
  expect(count()).toBe(0)
  expect(container.querySelector('[style]')?.getAttribute('style')).toContain('radial-gradient(circle closest-side')
  media.matches = false
  act(() => { media.dispatchEvent(new Event('change')) })
  expect(count()).toBe(6)
  media.matches = true
  act(() => { media.dispatchEvent(new Event('change')) })
  expect(count()).toBe(0)
  const unsubscribe = vi.spyOn(media, 'removeEventListener')
  unmount()
  expect(unsubscribe).toHaveBeenCalledWith('change', expect.any(Function))
})
