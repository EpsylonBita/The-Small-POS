import React from 'react';
import { createPortal } from 'react-dom';
import { cn } from '../../utils/cn';
import { burstWater, waterInertia, waterTrail } from './water-motion';
import { WaterDrop } from './WaterDrop';
import { WaterGlass } from './WaterGlass';
import './water-orb.css';

interface FloatingActionButtonProps extends React.ButtonHTMLAttributes<HTMLButtonElement> {
  className?: string;
  icon?: React.ReactNode;
  effect?: 'animated' | 'static';
  movable?: boolean;
  /** Hide the launcher while its picker owns the screen, without losing its position. */
  suspended?: boolean;
  positionStorageKey?: string;
}

type FabPosition = {
  left: number;
  top: number;
};

type DragState = {
  pointerId: number;
  startX: number;
  startY: number;
  originLeft: number;
  originTop: number;
  width: number;
  height: number;
  hasMoved: boolean;
  lastPosition: FabPosition | null;
};

type StoredFabPosition = {
  xRatio: number;
  yRatio: number;
};

const DEFAULT_POSITION_STORAGE_KEY = 'pos-floating-action-button-position';
const DRAG_MARGIN = 12;
const DRAG_THRESHOLD = 6;
const FALLBACK_BUTTON_SIZE = 92;
const MIN_MEASURED_BUTTON_SIZE = 48;

const clampRatio = (ratio: number): number => Math.min(Math.max(0, ratio), 1);

const getMeasuredButtonSize = (rect: DOMRect): { width: number; height: number } => ({
  width: rect.width >= MIN_MEASURED_BUTTON_SIZE ? rect.width : FALLBACK_BUTTON_SIZE,
  height: rect.height >= MIN_MEASURED_BUTTON_SIZE ? rect.height : FALLBACK_BUTTON_SIZE,
});

const clampPosition = (position: FabPosition, width: number, height: number): FabPosition => {
  if (typeof window === 'undefined') {
    return position;
  }

  const maxLeft = Math.max(DRAG_MARGIN, window.innerWidth - width - DRAG_MARGIN);
  const maxTop = Math.max(DRAG_MARGIN, window.innerHeight - height - DRAG_MARGIN);

  return {
    left: Math.min(Math.max(DRAG_MARGIN, position.left), maxLeft),
    top: Math.min(Math.max(DRAG_MARGIN, position.top), maxTop),
  };
};

const positionToStoredRatio = (position: FabPosition, width: number, height: number): StoredFabPosition | null => {
  if (typeof window === 'undefined') {
    return null;
  }

  const availableWidth = Math.max(1, window.innerWidth - width - DRAG_MARGIN * 2);
  const availableHeight = Math.max(1, window.innerHeight - height - DRAG_MARGIN * 2);

  return {
    xRatio: clampRatio((position.left - DRAG_MARGIN) / availableWidth),
    yRatio: clampRatio((position.top - DRAG_MARGIN) / availableHeight),
  };
};

const storedRatioToPosition = (storedPosition: StoredFabPosition, width: number, height: number): FabPosition => {
  if (typeof window === 'undefined') {
    return { left: DRAG_MARGIN, top: DRAG_MARGIN };
  }

  const availableWidth = Math.max(1, window.innerWidth - width - DRAG_MARGIN * 2);
  const availableHeight = Math.max(1, window.innerHeight - height - DRAG_MARGIN * 2);

  return clampPosition(
    {
      left: DRAG_MARGIN + clampRatio(storedPosition.xRatio) * availableWidth,
      top: DRAG_MARGIN + clampRatio(storedPosition.yRatio) * availableHeight,
    },
    width,
    height
  );
};

const readStoredPosition = (storageKey: string, width: number, height: number): StoredFabPosition | null => {
  if (typeof window === 'undefined') {
    return null;
  }

  try {
    const rawPosition = window.localStorage.getItem(storageKey);
    if (!rawPosition) {
      return null;
    }

    const parsed = JSON.parse(rawPosition) as Partial<FabPosition & StoredFabPosition>;
    const xRatio = parsed.xRatio;
    const yRatio = parsed.yRatio;
    if (typeof xRatio === 'number' && typeof yRatio === 'number' && Number.isFinite(xRatio) && Number.isFinite(yRatio)) {
      return { xRatio: clampRatio(xRatio), yRatio: clampRatio(yRatio) };
    }

    const left = parsed.left;
    const top = parsed.top;
    if (typeof left !== 'number' || typeof top !== 'number' || !Number.isFinite(left) || !Number.isFinite(top)) {
      return null;
    }

    return positionToStoredRatio(clampPosition({ left, top }, width, height), width, height);
  } catch {
    return null;
  }
};

const FloatingActionButton = React.forwardRef<HTMLButtonElement, FloatingActionButtonProps>(
  ({ className, effect = 'animated', icon, style, disabled, movable = false, suspended = false, positionStorageKey, onClick, title, 'aria-label': ariaLabel, ...props }, ref) => {
    // Touchscreen POS: never forward a native `title` onto the button (it renders a hover tooltip).
    // Preserve the caller's intent by falling back to the title string as the accessible name.
    const resolvedAriaLabel = ariaLabel ?? title;
    const wrapperRef = React.useRef<HTMLDivElement | null>(null);
    const lensRef = React.useRef<HTMLSpanElement>(null);
    const inertiaRef = React.useRef<ReturnType<typeof waterInertia> | null>(null);
    const trailRef = React.useRef<ReturnType<typeof waterTrail> | null>(null);
    const dragStateRef = React.useRef<DragState | null>(null);
    const storedPositionRef = React.useRef<StoredFabPosition | null>(null);
    const suppressClickRef = React.useRef(false);
    const burstRef = React.useRef<ReturnType<typeof burstWater>>(undefined);
    const blocked = disabled || suspended;
    const [dragPosition, setDragPosition] = React.useState<FabPosition | null>(null);
    const [isDragging, setIsDragging] = React.useState(false);
    const storageKey = positionStorageKey ?? DEFAULT_POSITION_STORAGE_KEY;

    const persistPosition = React.useCallback(
      (position: FabPosition) => {
        if (!movable || typeof window === 'undefined') {
          return;
        }

        const node = wrapperRef.current;
        const rect = node?.getBoundingClientRect();
        if (!rect) {
          return;
        }
        const { width, height } = getMeasuredButtonSize(rect);

        const storedPosition = positionToStoredRatio(position, width, height);
        if (!storedPosition) {
          return;
        }

        try {
          storedPositionRef.current = storedPosition;
          window.localStorage.setItem(storageKey, JSON.stringify(storedPosition));
        } catch {
          // localStorage can be unavailable in restricted webviews.
        }
      },
      [movable, storageKey]
    );

    React.useLayoutEffect(() => {
      if (!movable) {
        setDragPosition(null);
        return;
      }

      const node = wrapperRef.current;
      if (!node) {
        return;
      }

      const restorePosition = () => {
        const rect = node.getBoundingClientRect();
        const { width, height } = getMeasuredButtonSize(rect);
        const storedPosition = readStoredPosition(storageKey, width, height);
        storedPositionRef.current = storedPosition;
        setDragPosition(storedPosition ? storedRatioToPosition(storedPosition, width, height) : null);
      };

      restorePosition();
      const frameId = window.requestAnimationFrame(restorePosition);
      return () => window.cancelAnimationFrame(frameId);
    }, [movable, storageKey]);

    React.useEffect(() => {
      if (!movable || typeof window === 'undefined') {
        return;
      }

      const handleResize = () => {
        const node = wrapperRef.current;
        if (!node) {
          return;
        }

        const rect = node.getBoundingClientRect();
        const { width, height } = getMeasuredButtonSize(rect);
        const storedPosition = storedPositionRef.current;
        setDragPosition(storedPosition ? storedRatioToPosition(storedPosition, width, height) : null);
      };

      window.addEventListener('resize', handleResize);
      return () => window.removeEventListener('resize', handleResize);
    }, [movable]);

    React.useLayoutEffect(() => {
      if (!suspended) return;
      // A shortcut may open the picker while this wrapper still owns a pointer.
      const drag = dragStateRef.current;
      const node = wrapperRef.current;
      if (drag && node) {
        if (node.hasPointerCapture?.(drag.pointerId)) node.releasePointerCapture(drag.pointerId);
        dragStateRef.current = null;
        suppressClickRef.current = false;
        setIsDragging(false);
      }
      return () => {
        // A very quick dismissal must not keep a previous burst running.
        burstRef.current?.();
        burstRef.current = undefined;
      };
    }, [suspended]);

    React.useEffect(() => {
      if (!movable || blocked || effect === 'static' || !lensRef.current) return;
      const inertia = waterInertia(lensRef.current);
      const trail = waterTrail();
      inertiaRef.current = inertia;
      trailRef.current = trail;
      return () => {
        trail.clear();
        trailRef.current = null;
        inertia.reset();
        inertiaRef.current = null;
      };
    }, [movable, blocked, effect]);

    const handlePointerDown = React.useCallback(
      (event: React.PointerEvent<HTMLDivElement>) => {
        if (!movable || blocked || event.button !== 0) {
          return;
        }

        const node = wrapperRef.current;
        if (!node) {
          return;
        }

        const rect = node.getBoundingClientRect();
        dragStateRef.current = {
          pointerId: event.pointerId,
          startX: event.clientX,
          startY: event.clientY,
          originLeft: rect.left,
          originTop: rect.top,
          width: rect.width,
          height: rect.height,
          hasMoved: false,
          lastPosition: dragPosition ?? { left: rect.left, top: rect.top },
        };

        try {
          event.currentTarget.setPointerCapture(event.pointerId);
        } catch {
          // Pointer capture can fail if the browser has already canceled the pointer.
        }
      },
      [blocked, dragPosition, movable]
    );

    const handlePointerMove = React.useCallback((event: React.PointerEvent<HTMLDivElement>) => {
      const dragState = dragStateRef.current;
      if (!dragState || event.pointerId !== dragState.pointerId) {
        return;
      }

      const deltaX = event.clientX - dragState.startX;
      const deltaY = event.clientY - dragState.startY;
      if (!dragState.hasMoved && Math.hypot(deltaX, deltaY) < DRAG_THRESHOLD) {
        return;
      }

      event.preventDefault();
      dragState.hasMoved = true;
      suppressClickRef.current = true;
      setIsDragging(true);

      const nextPosition = clampPosition(
        {
          left: dragState.originLeft + deltaX,
          top: dragState.originTop + deltaY,
        },
        dragState.width,
        dragState.height
      );

      const previous = dragState.lastPosition;
      if (previous) {
        const dx = nextPosition.left - previous.left;
        const dy = nextPosition.top - previous.top;
        inertiaRef.current?.pull(dx, dy);
        trailRef.current?.move(previous.left + dragState.width / 2, previous.top + dragState.height / 2,
          dx, dy, dragState.width);
      }
      dragState.lastPosition = nextPosition;
      setDragPosition(nextPosition);
    }, []);

    const finishDrag = React.useCallback(
      (event: React.PointerEvent<HTMLDivElement>) => {
        const dragState = dragStateRef.current;
        if (!dragState || event.pointerId !== dragState.pointerId) {
          return;
        }

        if (dragState.hasMoved && dragState.lastPosition) {
          event.preventDefault();
          persistPosition(dragState.lastPosition);
        }

        try {
          event.currentTarget.releasePointerCapture(event.pointerId);
        } catch {
          // The pointer may already be released by the browser.
        }

        dragStateRef.current = null;
        setIsDragging(false);
        window.setTimeout(() => {
          suppressClickRef.current = false;
        }, 150);
      },
      [persistPosition]
    );

    const pop = React.useCallback((tap: MouseEvent) => {
      if (effect !== 'animated') return;
      burstRef.current?.();
      burstRef.current = burstWater(wrapperRef.current, tap);
    }, [effect]);

    const handleButtonClick = React.useCallback(
      (event: React.MouseEvent<HTMLButtonElement>) => {
        if (suppressClickRef.current) {
          event.preventDefault();
          event.stopPropagation();
          suppressClickRef.current = false;
          return;
        }

        onClick?.(event);
        pop(event.nativeEvent);
      },
      [onClick, pop]
    );

    const handleWrapperClick = React.useCallback(
      (event: React.MouseEvent<HTMLDivElement>) => {
        if (!movable || blocked || event.target !== event.currentTarget) {
          return;
        }

        if (suppressClickRef.current) {
          event.preventDefault();
          event.stopPropagation();
          suppressClickRef.current = false;
          return;
        }

        onClick?.(event as unknown as React.MouseEvent<HTMLButtonElement>);
        pop(event.nativeEvent);
      },
      [blocked, movable, onClick, pop]
    );

    const defaultPositioningStyle: React.CSSProperties = dragPosition
      ? {
          left: `${dragPosition.left}px`,
          top: `${dragPosition.top}px`,
          right: 'auto',
          bottom: 'auto',
        }
      : {
          right: '1.25rem',
          bottom: 'calc(1.25rem + env(safe-area-inset-bottom))',
        };

    const wrapperStyle = dragPosition
      ? { ...style, ...defaultPositioningStyle }
      : { ...defaultPositioningStyle, ...style };

    const floatingButton = (
      <div
        ref={wrapperRef}
        data-page-motion-skip="true"
        data-suspended={suspended || undefined}
        className={cn(
          'fixed z-900',
          'w-21 h-21 sm:w-23 sm:h-23 rounded-full',
          'pos-fab-halo',
          effect === 'animated' ? 'pos-fab-halo--animated' : 'pos-fab-halo--static',
          movable && 'pos-fab-halo--movable',
          isDragging && 'pos-fab-halo--dragging',
          disabled && 'pos-fab-halo--disabled',
          className
        )}
        style={wrapperStyle}
        onPointerDown={handlePointerDown}
        onPointerMove={handlePointerMove}
        onPointerUp={finishDrag}
        onPointerCancel={finishDrag}
        onClick={handleWrapperClick}
      >
        <button
          ref={ref}
          inert={suspended}
          disabled={blocked}
          onClick={handleButtonClick}
          className={cn(
            'w-full h-full rounded-full',
            'flex items-center justify-center isolate',
            'focus:outline-hidden focus-visible:ring-2 focus-visible:ring-(--pos-s-fg) focus-visible:ring-offset-2',
            'touch-action-manipulation',
            'text-white',
            'pos-fab',
            effect === 'animated' ? 'pos-fab--animated' : 'pos-fab--static',
            disabled && 'pos-fab--disabled',
          )}
          aria-label={resolvedAriaLabel}
          {...props}
        >
          <span aria-hidden="true" ref={lensRef} className="pos-fab__lens">
            <WaterGlass enabled={effect === 'animated' && !disabled && icon == null}>
              <WaterDrop animated={effect === 'animated' && !disabled} withPlus={icon == null} />
            </WaterGlass>
          </span>
          {icon != null && <span aria-hidden="true" className="pos-fab__overlay">{icon}</span>}
        </button>
      </div>
    );

    return typeof document !== 'undefined' && document.body
      ? createPortal(floatingButton, document.body)
      : floatingButton;
  }
);

FloatingActionButton.displayName = 'FloatingActionButton';

export { FloatingActionButton }; 
