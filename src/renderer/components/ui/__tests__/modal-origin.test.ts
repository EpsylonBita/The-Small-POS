import { beforeEach, describe, expect, it } from 'vitest'
import {
  registerOpenGlassModal,
  resetModalOriginForTests,
  takeOverBackdrop,
} from '../modal-origin'

describe('glass modal backdrop handoff', () => {
  beforeEach(() => resetModalOriginForTests())

  it('ignores the incoming window itself and entries already released', () => {
    const backdrop = document.createElement('div')
    const incoming = { isOpen: () => false, backdrop: () => backdrop }
    registerOpenGlassModal(incoming)
    const release = registerOpenGlassModal({ isOpen: () => false, backdrop: () => backdrop })
    release()
    expect(takeOverBackdrop(incoming)).toBe(false)
    expect(backdrop.style.opacity).toBe('')
    expect(backdrop.style.animation).toBe('')
  })

  it('takes over the backdrop of a closing window only, never of one that stays open', () => {
    const closingBackdrop = document.createElement('div')
    const openBackdrop = document.createElement('div')
    const closing = { isOpen: () => false, backdrop: () => closingBackdrop }
    const stillOpen = { isOpen: () => true, backdrop: () => openBackdrop }
    const incoming = { isOpen: () => true, backdrop: () => document.createElement('div') }
    const releaseOpen = registerOpenGlassModal(stillOpen)
    registerOpenGlassModal(incoming)

    // Opened on top of a window that stays: not a replacement.
    expect(takeOverBackdrop(incoming)).toBe(false)
    expect(openBackdrop.style.opacity).toBe('')

    const releaseClosing = registerOpenGlassModal(closing)
    expect(takeOverBackdrop(incoming)).toBe(true)
    expect(closingBackdrop.style.opacity).toBe('0')
    expect(closingBackdrop.style.animation).toBe('none')
    expect(openBackdrop.style.opacity).toBe('')

    releaseClosing()
    releaseOpen()
    expect(takeOverBackdrop(incoming)).toBe(false)
  })
})
