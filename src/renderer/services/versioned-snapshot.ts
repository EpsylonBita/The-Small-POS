/** A version is reusable only for a complete, stable, scope-matched snapshot. */
export interface Snapshot<T> { scope: string; version: string | null; value: T }
export class SnapshotAccessError extends Error {}
type Revision = string | null | { version: string; content: string };
function revision(value: Revision) {
  return value !== null && typeof value === 'object' ? value : { version: value, content: null };
}
export class VersionedSnapshot<T> {
  private current: Snapshot<T> | null = null;
  // A catalogue save can fail while the newer prices remain usable in memory.
  private dirty = false;
  // A restored snapshot has not had a complete read in this run.
  private content: string | null = null;
  private inFlight: Promise<T> | null = null;
  private loading: Promise<void> | null = null;
  private generation = 0;
  private scope = '';
  constructor(private readonly deps: {
    version(): Promise<Revision>;
    fetch(matchingContent?: T): Promise<T>;
    load(scope: string): Snapshot<T> | null | Promise<Snapshot<T> | null>;
    hasPending?(): Promise<boolean>;
    save(snapshot: Snapshot<T> | null, scope: string, previous?: Snapshot<T>): void | Promise<void | false>;
  }) {}
  reset(scope = ''): void {
    this.generation++;
    this.scope = scope;
    this.inFlight = null;
    this.current = null;
    this.dirty = false;
    this.content = null;
    this.loading = null;
    if (!scope) return;
    const generation = this.generation;
    const loaded = this.deps.load(scope);
    if (loaded instanceof Promise) {
      this.loading = loaded.then(snapshot => {
        if (generation === this.generation && snapshot?.scope === scope) this.current = snapshot;
      });
    } else if (loaded?.scope === scope) this.current = loaded;
  }
  async cached(scope: string): Promise<T | null> {
    if (scope !== this.scope) this.reset(scope);
    const generation = this.generation;
    await this.loading;
    if (generation !== this.generation) throw new Error('Snapshot identity changed');
    return this.current?.value ?? null;
  }
  read(scope: string, force = false): Promise<T> {
    if (!scope) return Promise.reject(new Error('Snapshot identity missing'));
    if (scope !== this.scope) this.reset(scope);
    if (this.inFlight) return this.inFlight;
    const generation = this.generation;
    const checkScope = () => { if (generation !== this.generation) throw new Error('Snapshot identity changed'); };
    const run = async () => {
      try {
        if (this.loading) {
          await this.loading;
          checkScope();
        }
        const { version: before, content } = revision(await this.deps.version());
        checkScope();
        if (!force && before !== null && this.current?.version === before) {
          if (this.dirty) {
            const saved = await this.deps.save(this.current, scope);
            checkScope();
            this.dirty = saved === false;
          }
          return this.current.value;
        }
        const baseline = !force && content !== null && this.content === content ? this.current?.value : undefined;
        const value = await this.deps.fetch(baseline);
        const { version: after, content: confirmed } = revision(await this.deps.version());
        checkScope();
        // Never replace a good snapshot with pages from different server revisions.
        if (before !== null && before !== after) throw new Error('Snapshot revision could not be confirmed after download');
        if (content !== null && confirmed !== null && confirmed !== content) {
          throw new Error('Snapshot content revision changed during download');
        }
        const snapshot = { scope, value, version: before !== null && before === after ? after : null };
        if (this.current && this.deps.hasPending) {
          const pending = await this.deps.hasPending();
          checkScope();
          if (pending) return this.current.value;
        }
        if (this.dirty || value !== this.current?.value) {
          const previous = this.dirty ? undefined : this.current ?? undefined;
          const saved = await this.deps.save(snapshot, scope, previous);
          checkScope();
          this.dirty = saved === false;
        }
        this.content = content === confirmed ? content : null;
        this.current = snapshot;
        return value;
      } catch (error) {
        checkScope();
        if (error instanceof SnapshotAccessError) { await this.revoke(); throw error; }
        // Failed pages/versions do not advance the marker or replace usable data.
        if (this.current) return this.current.value;
        throw error;
      }
    };
    const promise = run().finally(() => { if (this.inFlight === promise) this.inFlight = null; });
    this.inFlight = promise;
    return promise;
  }
  async revoke(scope = this.scope): Promise<void> {
    this.reset();
    await this.deps.save(null, scope);
  }
}

export async function fetchAllPages<T>(read: (offset: number) => Promise<{ rows: T[]; pagination: { hasMore: boolean; nextOffset: number | null } }>): Promise<T[]> {
  const rows: T[] = [];
  let offset = 0;
  for (;;) {
    const page = await read(offset);
    rows.push(...page.rows);
    if (page.pagination.hasMore === false) return rows;
    const next = page.pagination.nextOffset;
    if (!page.rows.length || !Number.isInteger(next) || next! <= offset) throw new Error('Invalid snapshot pagination');
    offset = next!;
  }
}
