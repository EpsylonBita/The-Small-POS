import React from 'react';
import { cleanup, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import PageLoadMotion from '../PageLoadMotion';
import { createPageMotionTransition, POS_MOTION_STAGGER_MAX_S } from '../page-motion';

afterEach(cleanup);

describe('POS route motion', () => {
  it('mounts a dense route without reading layout or hiding its interactive descendants', () => {
    const reads = vi.spyOn(HTMLElement.prototype, 'offsetParent', 'get').mockImplementation(() => document.body);
    const { container } = render(
      <PageLoadMotion animationKey="menu" className="h-full">
        <section>
          {Array.from({ length: 100 }, (_, i) => <button key={i}>{i}</button>)}
        </section>
        <div role="dialog" />
      </PageLoadMotion>,
    );

    expect(reads).toHaveBeenCalledTimes(0);
    expect(container.firstElementChild).toHaveClass('h-full');
    expect(container.firstElementChild).not.toHaveClass('will-change-transform');
    expect(screen.getByText('99')).toBeVisible();
    expect(screen.getByRole('dialog')).toBeVisible();
  });

  it('caps the entrance delay even for the last row on a dense page', () => {
    expect(createPageMotionTransition(99).delay).toBe(POS_MOTION_STAGGER_MAX_S);
  });
});
