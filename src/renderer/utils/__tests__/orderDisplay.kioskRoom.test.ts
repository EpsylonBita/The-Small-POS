import { describe, expect, it } from 'vitest'
import { localizeKioskContextName } from '../orderDisplay'

// Hotel simulation #43 (28/11/2026): the approval window and the list showed the kiosk's «Room 101».
describe('localizeKioskContextName', () => {
  const roomLabel = (n: string) => `Δωμάτιο ${n}`
  it('shows a room-QR order as the screen language room label', () => {
    expect(localizeKioskContextName('Room 101', roomLabel)).toBe('Δωμάτιο 101')
    expect(localizeKioskContextName('  Room 2B ', roomLabel)).toBe('Δωμάτιο 2B')
  })
  it('leaves every other name untouched', () => {
    for (const name of ['Maria Schmidt', 'Roomservice', 'Δωμάτιο 201 — John Carter', '']) {
      expect(localizeKioskContextName(name, roomLabel)).toBe(name)
    }
  })
})
