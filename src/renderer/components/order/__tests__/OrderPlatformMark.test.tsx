import React from 'react'
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { OrderPlatformMark } from '../OrderPlatformMark'

describe('OrderPlatformMark', () => {
  afterEach(cleanup)

  it.each([
    'wolt', 'efood', 'box', 'glovo', 'bolt_food', 'uber_eats', 'just_eat_takeaway',
    'deliveroo', 'foodora', 'smood', 'booking', 'tripadvisor', 'airbnb',
  ])('uses local artwork and exposes one readable logo for %s', (platform) => {
    render(<OrderPlatformMark platform={platform} />)
    const logo = screen.getByRole('img')
    expect(logo).toHaveAccessibleName()
    expect(logo.getAttribute('src')).toBeTruthy()
    expect(logo.getAttribute('src')).not.toMatch(/^(https?:)?\/\//)
  })

  it('leaves internal orders unbranded and recovers from a broken image on a different platform', () => {
    const { container, rerender } = render(<OrderPlatformMark platform="kiosk" />)
    expect(container).toBeEmptyDOMElement()
    rerender(<OrderPlatformMark platform="box_gr" />)
    fireEvent.error(screen.getByAltText('BOX'))
    expect(screen.getByText('BOX')).toBeVisible()
    rerender(<OrderPlatformMark platform="wolt" />)
    expect(screen.getByRole('img', { name: 'Wolt' })).toBeVisible()
  })
})
