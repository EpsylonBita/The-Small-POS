import React, { useLayoutEffect, useRef } from 'react';
import { mountWinter } from './winterScene';
import village from './village.svg';
import sleigh from './sleigh.svg';
import './scene.css';

// Both layers share the signed-in content box, below the native title bar.
// Neither layer owns an action or wraps any till controls.
export default function ChristmasScene({ day }: { day: boolean }) {
  const sky = useRef<HTMLDivElement>(null);
  const front = useRef<HTMLDivElement>(null);
  const scene = useRef<ReturnType<typeof mountWinter> | null>(null);
  useLayoutEffect(() => {
    if (!sky.current || !front.current) return;
    const fx = mountWinter(sky.current, front.current);
    scene.current = fx;
    return () => {
      fx?.dispose();
      scene.current = null;
    };
  }, []);
  useLayoutEffect(() => {
    scene.current?.setDay(day);
  }, [day]);
  return (
    <>
      <div ref={sky} className="pos-winter-sky" data-day={day} aria-hidden="true">
        <canvas data-winter-fx="stars" />
        <div data-winter-fx="aurora" />
        <div data-winter-fx="luna">
          <div className="winter-moon" />
        </div>
        <canvas data-winter-fx="ridge" />
        <img src={village} alt="" data-winter-fx="village" draggable={false} />
        <canvas data-winter-fx="tails" />
        <img src={sleigh} alt="" data-winter-fx="sleigh" draggable={false} />
        <canvas data-winter-fx="fir" />
        <canvas data-winter-fx="lit" />
      </div>
      <div ref={front} className="pos-winter-snow" aria-hidden="true">
        <canvas data-winter-fx="banks" />
        <canvas data-winter-fx="flakes" />
      </div>
    </>
  );
}
