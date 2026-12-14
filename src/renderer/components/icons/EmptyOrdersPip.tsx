import React, { useLayoutEffect, useRef, useState } from 'react';
import { useTheme } from '../../contexts/theme-context';
import still from '../../assets/pip.webp';
import nightStill from '../../assets/pip-night.webp';
import nightPoses from '../../assets/pip-night-poses.webp';
import poses from '../../assets/pip-poses.webp';
import { columns, rows } from '../../assets/pip-motion.json';
import { pipDrop, pipDropMs, pipScenes, planPipExit, planPipScene } from './pipMotion';
import type { PipPosition } from './pipMotion';
import './EmptyOrdersPip.css';

const activityPauseMs = 30_000;
const motionQuery = '(prefers-reduced-motion: no-preference)';
const rest = { pose: 0, x: 0, y: 0 };

// Continue the rotation across visits to an empty lane.
let nextExit = 1;
let nextScene = 0;

export const EmptyOrdersPip: React.FC<{ show: boolean; title: string }> = ({ show, title }) => {
  // Both skins use the same pose indices. Swap the sources on the live picture
  // without restarting the animation or the pause between activities.
  const night = useTheme().resolvedTheme === 'dark';
  const ref = useRef<HTMLPictureElement>(null);
  const position = useRef<PipPosition>(rest);
  const [present, setPresent] = useState(false);
  const mounted = show || present;

  useLayoutEffect(() => {
    const actor = ref.current;
    const lane = actor?.parentElement;
    const image = actor?.querySelector('img');
    if (!actor || !lane || !image) return;
    const motion = window.matchMedia?.(motionQuery);
    let entered = false;
    const direction = Math.sign(position.current.x) || nextExit;
    let timer: number;
    let animation: number;

    const cancel = () => {
      window.clearTimeout(timer);
      window.cancelAnimationFrame?.(animation);
    };
    const paint = (frame: PipPosition) => {
      position.current = frame;
      image.style.left = `${-(frame.pose % columns) * 100}%`;
      image.style.top = `${-Math.floor(frame.pose / columns) * 100}%`;
      actor.style.transform = `translate3d(${frame.x}px,${frame.y}px,0)`;
    };
    const play = () => {
      if (!actor.offsetWidth) return;
      const frames = planPipScene(pipScenes[nextScene], lane.clientWidth, actor.offsetWidth);
      nextScene = (nextScene + 1) % pipScenes.length;
      const start = performance.now();
      let index = 0;
      let last = -1;
      const tick = (now: number) => {
        while (index < frames.length && frames[index].until <= now - start) index++;
        if (index === frames.length) {
          paint(rest);
          timer = window.setTimeout(play, activityPauseMs);
          return;
        }
        if (last !== index) {
          last = index;
          paint({ ...frames[index], y: 0 });
        }
        animation = requestAnimationFrame(tick);
      };
      animation = requestAnimationFrame(tick);
    };
    const remove = () => {
      position.current = rest;
      nextExit = -direction;
      setPresent(false);
    };

    const animate = () => {
      cancel();
      const size = actor.offsetWidth;
      if (!motion?.matches || document.hidden) {
        if (!show) return remove();
        paint(rest);
        actor.style.visibility = '';
        return;
      }
      if (!size || !image.naturalWidth || image.currentSrc === image.src) {
        // A compact lane may only show the heading. Let its fade finish too.
        if (!show) timer = window.setTimeout(remove, 300);
        actor.style.visibility = 'hidden';
        return;
      }
      actor.style.visibility = '';
      if (show && entered) {
        paint(rest);
        timer = window.setTimeout(play, activityPauseMs);
        return;
      }
      const top = actor.offsetTop;
      const distance = top + size;
      const exit = show ? null : planPipExit(position.current, direction, size, distance, lane.clientHeight - top);
      const duration = exit?.duration ?? pipDropMs;
      const start = performance.now();
      const tick = (now: number) => {
        const t = Math.min(1, Math.max(0, (now - start) / duration));
        paint(exit ? exit.frame(t) : pipDrop(t, distance));
        if (t < 1) animation = requestAnimationFrame(tick);
        else if (show) {
          entered = true;
          timer = window.setTimeout(play, 2400);
        } else remove();
      };
      tick(start);
    };

    if (show) setPresent(true);
    animate();
    const loaded = () => {
      if (show && actor.style.visibility === 'hidden') animate();
    };
    image.addEventListener('load', loaded);
    motion?.addEventListener?.('change', animate);
    document.addEventListener('visibilitychange', animate);
    window.addEventListener('resize', animate);
    return () => {
      cancel();
      image.removeEventListener('load', loaded);
      motion?.removeEventListener?.('change', animate);
      document.removeEventListener('visibilitychange', animate);
      window.removeEventListener('resize', animate);
    };
  }, [show, mounted]);

  if (!mounted) return null;
  return (
    <div className="orders-empty pip-stage" data-orders-empty={show || undefined}
      role={show ? 'status' : undefined} aria-hidden={!show}>
      <picture ref={ref} className="orders-pip" data-empty-orders-pip aria-hidden="true">
        <source media={motionQuery} srcSet={night ? nightPoses : poses} />
        <img alt="" draggable={false} src={night ? nightStill : still} width={304} height={304}
          style={{ '--columns': columns, '--rows': rows } as React.CSSProperties} />
      </picture>
      <h2>{title}</h2>
    </div>
  );
};
