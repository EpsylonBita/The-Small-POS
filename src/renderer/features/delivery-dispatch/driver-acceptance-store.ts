import { create } from 'zustand';
import {
  acceptanceSnapshot, EMPTY_ACCEPTANCE, projectAcceptance, type AcceptanceSnapshot, type AcceptanceStates,
  type AssignmentRead,
} from './driver-acceptance';
import { readDriverDuty, type DriverDutyRead } from './driver-duty';

interface DriverAcceptanceStore {
  snapshot: AcceptanceSnapshot | null;
  duty: DriverDutyRead | null;
  states: AcceptanceStates;
  firstSeenByAssignment: ReadonlyMap<string, number>;
}

const initialState: DriverAcceptanceStore = {
  snapshot: null, duty: null, states: EMPTY_ACCEPTANCE, firstSeenByAssignment: new Map(),
};

export const useDriverAcceptance = create<DriverAcceptanceStore>(() => initialState);

export function setDriverAssignmentRead(read: AssignmentRead | null) {
  const { firstSeenByAssignment } = useDriverAcceptance.getState();
  const snapshot = acceptanceSnapshot(read, firstSeenByAssignment);
  useDriverAcceptance.setState({
    snapshot,
    duty: readDriverDuty(read),
    states: projectAcceptance(snapshot, Date.now()),
    // A failed read hides the current display without restarting the wait on recovery.
    firstSeenByAssignment: snapshot?.firstSeenByAssignment ?? firstSeenByAssignment,
  });
}

export function resetDriverAcceptance() {
  useDriverAcceptance.setState(initialState);
}

export function tickDriverAcceptance() {
  const { snapshot, states } = useDriverAcceptance.getState();
  if (!snapshot?.assignments.length) return;
  const next = projectAcceptance(snapshot, Date.now());
  if (next !== states) useDriverAcceptance.setState({ states: next });
}
