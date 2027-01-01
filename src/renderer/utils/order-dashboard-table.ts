import type { RestaurantTable } from "../types/tables";
import { tableHoldsOpenWork } from './tableOrderFlow';

export const showFinishingTable = (table: RestaurantTable) =>
  tableHoldsOpenWork(table) || Boolean(table.tableSessionId);

const parseDateMs = (value: unknown): number | null => {
  if (!value) return null;
  const parsed = new Date(String(value)).getTime();
  return Number.isFinite(parsed) ? parsed : null;
};

export const formatOccupiedSince = (value: unknown, nowMs: number): string | null => {
  const startedMs = parseDateMs(value);
  if (!startedMs) return null;

  const elapsedMinutes = Math.max(0, Math.floor((nowMs - startedMs) / 60000));
  const hours = Math.floor(elapsedMinutes / 60);
  const minutes = elapsedMinutes % 60;
  const duration = hours > 0 ? `${hours}h ${minutes}m` : `${minutes}m`;
  const time = new Date(startedMs).toLocaleTimeString([], {
    hour: "2-digit",
    minute: "2-digit",
  });

  return `${time} · ${duration}`;
};

export const readTableBalance = (table: Pick<RestaurantTable, "balance" | "unpaidBalance">) => {
  const balance = table.balance || {};
  const total = Math.max(0, Number(balance.order_total ?? 0) || 0);
  const due = Math.max(
    0,
    Number(table.unpaidBalance ?? balance.outstanding_balance ?? 0) || 0,
  );
  const paid = Math.max(
    0,
    Number(balance.paid_total ?? (total > 0 ? total - due : 0)) || 0,
  );
  const tips = Math.max(0, Number(balance.tip_total ?? 0) || 0);
  return { total, paid, due, tips };
};
