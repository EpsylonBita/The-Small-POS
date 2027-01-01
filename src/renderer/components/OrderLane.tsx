import React from 'react';
import type { Order } from '../types/orders';
import { shouldShowInStandardOrderLane } from '../utils/tableOrderFlow';
import './order-departure.css';

interface LaneProps {
  active: boolean;
  rows: readonly Order[];
  hasRepairs?: boolean;
  orders: readonly Order[];
  className: string;
  children: React.ReactNode;
}

interface Row {
  node: HTMLElement;
  rect: DOMRect;
  leaves: boolean;
}

// Only a confirmed status change takes a card out of the lane. Searching, changing
// tabs and refreshing the store must not make a still-active order look delivered.
const hasActiveStatus = ({ status }: Order) =>
  shouldShowInStandardOrderLane({ status }, { tablesModuleAvailable: false });

function trajectory(rect: DOMRect, index: number, direction: number) {
  const side = index % 2 ? -direction : direction;
  const tumble = index % 3;
  const lift = [320, 225, 395][tumble];
  const distance = window.innerHeight - rect.top + rect.width * .35;
  const drift = side * Math.min(rect.width * .3, [230, 165, 115][tumble]);
  const roll = side * [39, 55, 26][tumble];
  const pitch = [-58, 41, 68][tumble];
  const depth = [120, 88, 140][tumble];
  const lens = Math.max(1050, rect.width * 1.55);

  // Sample the impulse and ballistic descent once. WebView2 interpolates only
  // transforms and opacity after that, even while more statuses are arriving.
  return Array.from({ length: 31 }, (_, frame) => {
    const t = frame / 30;
    const kick = 1 - Math.pow(1 - Math.min(1, t / .22), 3);
    const x = drift * (.08 * kick + .92 * t);
    const y = (distance + lift) * t * t - lift * t;
    const z = depth * kick - (depth + 50) * t * t;
    const bank = roll * (.08 * kick + .35 * t + .57 * t * t);
    const yaw = side * (9 * kick + 6 * t);
    const tilt = pitch * (.2 * kick + .8 * t);
    return {
      transform: `perspective(${lens}px) translate3d(${x}px,${y}px,${z}px) rotateZ(${bank}deg) rotateY(${yaw}deg) rotateX(${tilt}deg)`,
      opacity: Math.min(1, (1 - t) / .37),
    };
  });
}

// React's snapshot runs before the old rows are detached. The native sale and
// status handlers don't wait for animation, and the new list stays interactive.
export class OrderLane extends React.Component<LaneProps, Record<string, never>, Row[] | null> {
  private viewport = React.createRef<HTMLDivElement>();
  private lifts = new Map<HTMLElement, Animation>();
  private falling = new Map<HTMLElement, Animation>();
  private lastDeparture = -Infinity;
  private sequence = 0;
  private direction = 1;

  getSnapshotBeforeUpdate(previous: LaneProps): Row[] | null {
    const list = this.viewport.current;
    if (!list || !previous.active || !this.props.active || previous.rows === this.props.rows ||
        !list.animate || window.matchMedia?.('(prefers-reduced-motion: reduce)').matches) return null;

    // The dashboard switches tabs one render before it replaces the filtered
    // rows. Require a transition from an active status, even on that render.
    const retained = new Set(this.props.rows.map(row => row.id));
    const removed = new Set(previous.rows
      .filter(row => !retained.has(row.id) && hasActiveStatus(row))
      .map(row => row.id));
    if (!removed.size) return null;
    const leaving = new Set(this.props.orders
      .filter(order => removed.has(order.id) && order.status && !hasActiveStatus(order))
      .map(order => order.id));
    if (!leaving.size) return null;

    const bounds = list.getBoundingClientRect();
    const gap = parseFloat(getComputedStyle(list).rowGap) || 0;
    let measureUntil = bounds.bottom;
    const rows: Row[] = [];
    for (let i = 0; i < list.children.length; i++) {
      const node = list.children[i] as HTMLElement;
      const rect = node.getBoundingClientRect();
      if (rect.top >= measureUntil) break;
      if (!rect.width || !rect.height || rect.bottom <= bounds.top) continue;
      const leaves = !node.hasAttribute('data-repair-id') && leaving.has(node.dataset.orderId ?? previous.rows[i]?.id);
      // Also lift the next cards into view, without dropping offscreen ones.
      if (leaves) {
        measureUntil += rect.height + gap;
        if (rect.top >= bounds.bottom) continue;
      }
      rows.push({ node, rect, leaves });
    }
    return rows.some(row => row.leaves) ? rows : null;
  }

  componentDidUpdate(_previous: LaneProps, _state: Record<string, never>, rows: Row[] | null) {
    if (!this.props.active) {
      this.stop();
      return;
    }
    if (!rows) return;
    const now = performance.now();
    // The native bulk action commits each order individually. Keep alternating
    // the impulse across consecutive commits as well as within one render.
    if (now - this.lastDeparture > 900) {
      this.sequence = 0;
      this.direction = Math.random() < .5 ? -1 : 1;
    }
    this.lastDeparture = now;

    // Read the actual destination after layout, including variable heights and
    // any scroll anchoring. An interrupted lift restarts at its current position.
    for (const { node } of rows) this.lifts.get(node)?.cancel();
    const shifts = rows.filter(row => !row.leaves && row.node.isConnected)
      .map(({ node, rect }) => ({ node, offset: rect.top - node.getBoundingClientRect().top }));
    for (const { node, offset } of shifts) {
      if (offset < 1) continue;
      const lift = node.animate([
        { transform: `translate3d(0,${offset}px,0)` },
        { transform: 'translate3d(0,0,0)' },
      ], { duration: 420, delay: 80, easing: 'cubic-bezier(.32,.72,0,1)', fill: 'backwards' });
      this.lifts.set(node, lift);
      lift.oncancel = lift.onfinish = () => {
        if (this.lifts.get(node) === lift) this.lifts.delete(node);
      };
    }
    for (const row of rows) {
      if (row.leaves) this.drop(row, this.sequence++);
    }
  }

  private drop({ node, rect }: Row, index: number) {
    const copy = node.cloneNode(true) as HTMLElement;
    copy.className = '';
    copy.dataset.orderFall = '';
    copy.inert = true;
    copy.setAttribute('aria-hidden', 'true');
    Object.assign(copy.style, {
      top: rect.top + 'px', left: rect.left + 'px',
      width: rect.width + 'px', height: rect.height + 'px',
    });
    document.body.appendChild(copy);
    const fall = copy.animate(trajectory(rect, index, this.direction), {
      duration: [860, 790, 940][index % 3], fill: 'forwards',
    });
    this.falling.set(copy, fall);
    fall.onfinish = fall.oncancel = () => {
      copy.remove();
      this.falling.delete(copy);
    };
  }

  private stop() {
    for (const [copy, animation] of this.falling) {
      copy.remove();
      animation.cancel();
    }
    this.falling.clear();
    for (const lift of this.lifts.values()) lift.cancel();
    this.lifts.clear();
  }

  componentWillUnmount() {
    this.stop();
  }

  render() {
    if (!this.props.rows.length && !this.props.hasRepairs) return this.props.children;
    return <div ref={this.viewport} className={this.props.className}>{this.props.children}</div>;
  }
}
