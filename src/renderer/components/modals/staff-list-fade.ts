import { attachScrollFade } from '../../utils/attachScrollFade';

// Mounted only while the staff directory is visible. React 19 calls the
// ref cleanup when the wizard leaves this step, including during exit motion.
export function attachStaffListFade(list: HTMLElement | null) {
  if (!list) return;
  const viewport = list.closest<HTMLElement>('.pos-scroll-room');
  if (!viewport) return;

  return attachScrollFade(viewport, list, '--staff-fade');
}
