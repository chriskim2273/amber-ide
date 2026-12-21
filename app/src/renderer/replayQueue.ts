/**
 * Bounded, ordered terminal writes for replay/delta deliveries.
 *
 * One logical wire frame stays one delivery: it is sliced (32 KiB by
 * default) and written through a single outstanding `term.write` callback
 * at a time, yielding to the scheduler once a synchronous turn exceeds
 * its millisecond budget. Later deliveries (live output included) wait
 * behind it, so bytes can never overtake a replay mid-parse.
 *
 * A delivery may carry the router's `{generation, deliveryId}` tag. The
 * `onParsed` hook fires only after the delivery's last slice callback —
 * i.e. after xterm has actually parsed it — and only for the current
 * generation: a superseded or disposed delivery is never acknowledged.
 * Untagged (legacy) deliveries are written and settled exactly as before,
 * just without an acknowledgement.
 *
 * A higher generation supersedes everything still queued from older
 * generations. An already-issued slice cannot be recalled, so it is the
 * barrier: the superseding delivery's reset runs only after that slice's
 * callback, wiping the partial prefix before the new frame lands. The
 * caller pairs this with a full replay (see router.ts): a delta is only
 * ever queued behind a fully parsed prefix.
 *
 * `enqueueBarrier` queues an action behind every delivery queued before
 * it — including all remaining slices of an in-flight logical write —
 * and ahead of everything queued after it. The action reads whatever
 * state it cares about when it EXECUTES, never when it was queued, so a
 * caller can re-evaluate the latest run state and terminal buffer at
 * that point. A barrier is dropped without running when a newer
 * generation supersedes it, when `invalidatePending()` replaces the
 * port lineage, or on disposal: a stale settle must never land after
 * the reset/replay that replaced the write it was queued behind.
 */

export const REPLAY_SLICE_BYTES = 32 * 1024
export const REPLAY_BUDGET_MS = 4

export interface ReplayDeliveryInput {
  data: Uint8Array
  /** Full-replay frame: settle modes after its last slice parses. */
  backlog?: boolean
  /** Reset terminal/key/image state once, before the first slice. */
  reset?: boolean
  generation?: number | undefined
  deliveryId?: number | undefined
}

export interface ReplayQueueHost {
  write(data: Uint8Array, done: () => void): void
  feedKeys(data: Uint8Array): void
  resetTerminal(): void
  settle(): void
}

export interface ReplayQueueOptions {
  sliceBytes?: number
  budgetMs?: number
  now?: () => number
  schedule?: (cb: () => void) => void
  /** Applied once per backlog delivery, before slicing (leading partial graphics). */
  trimLeadingGraphics?: (data: Uint8Array) => Uint8Array
  onParsed?: (generation: number, deliveryId: number) => void
}

interface QueuedDelivery {
  kind: 'delivery'
  data: Uint8Array
  hadData: boolean
  backlog: boolean
  reset: boolean
  generation: number | undefined
  deliveryId: number | undefined
  offset: number
  started: boolean
  superseded: boolean
}

interface QueuedBarrier {
  kind: 'barrier'
  /** Generation lineage at enqueue time; a mismatch at execution drops it. */
  generation: number
  run: () => void
}

type QueuedItem = QueuedDelivery | QueuedBarrier

export class ReplayQueue {
  private readonly sliceBytes: number
  private readonly budgetMs: number
  private readonly now: () => number
  private readonly schedule: (cb: () => void) => void
  private queue: QueuedItem[] = []
  private active: QueuedDelivery | null = null
  private writing = false
  private pumping = false
  private disposed = false
  // Highest generation seen; -1 accepts any first generation (a reacquired
  // port restarts the router's numbering, see invalidatePending()).
  private generation = -1

  constructor(
    private readonly host: ReplayQueueHost,
    private readonly options: ReplayQueueOptions = {},
  ) {
    this.sliceBytes = options.sliceBytes ?? REPLAY_SLICE_BYTES
    this.budgetMs = options.budgetMs ?? REPLAY_BUDGET_MS
    this.now = options.now ?? (() => performance.now())
    this.schedule = options.schedule ?? ((cb) => { setTimeout(cb, 0) })
  }

  /** Items not yet fully written/executed (including the active one). */
  get pendingCount(): number {
    return this.queue.length
  }

  get busy(): boolean {
    return this.active !== null || this.writing || this.queue.some((d) => d.kind === 'barrier')
  }

  enqueue(input: ReplayDeliveryInput): void {
    if (this.disposed) return
    const generation = input.generation ?? undefined
    if (generation !== undefined) {
      if (generation < this.generation) return // stale generation: drop silently
      if (generation > this.generation) this.supersedeOlder(generation)
    }
    const delivery: QueuedDelivery = {
      kind: 'delivery',
      data: input.data,
      hadData: input.data.length > 0,
      backlog: input.backlog === true,
      reset: input.reset === true,
      generation,
      deliveryId: input.deliveryId,
      offset: 0,
      started: false,
      superseded: false,
    }
    this.queue.push(delivery)
    this.pump()
  }

  /**
   * Run `run` after every delivery queued before this call — all slices
   * of an in-flight logical write included — and before anything queued
   * afterwards. `run` must read its inputs (latest run state, current
   * buffer) when it executes. Dropped without running if a newer
   * generation supersedes it, `invalidatePending()` replaces the port
   * lineage, or the queue is disposed first.
   */
  enqueueBarrier(run: () => void): void {
    if (this.disposed) return
    this.queue.push({ kind: 'barrier', generation: this.generation, run })
    this.pump()
  }

  /**
   * Drop every pending delivery without acknowledging any of them and
   * forget the generation lineage. Used when a pane re-acquires its port:
   * the new router restarts generation numbering and answers the fresh
   * attach with a full replay, which makes the old prefix irrelevant.
   */
  invalidatePending(): void {
    if (this.disposed) return
    this.generation = -1
    if (this.active) this.active.superseded = true
    this.queue = this.queue.filter((d) => d === this.active)
    this.pump()
  }

  /** Never acknowledge or settle anything after disposal. */
  dispose(): void {
    this.disposed = true
    this.queue = []
    this.active = null
  }

  private supersedeOlder(generation: number): void {
    this.generation = generation
    if (this.active) this.active.superseded = true
    // The active delivery keeps its queue slot until its outstanding
    // callback (if any) has fired; everything behind it is dropped now.
    this.queue = this.queue.filter((d) => d === this.active)
  }

  private pump(): void {
    if (this.pumping || this.writing || this.disposed) return
    this.pumping = true
    try {
      const turnStart = this.now()
      for (;;) {
        const delivery = this.active ?? this.queue[0]
        if (!delivery) return
        if (delivery.kind === 'barrier') {
          this.dropHead(delivery)
          // Stale lineage (superseded/invalidated since enqueue): never run.
          if (!this.disposed && delivery.generation === this.generation) delivery.run()
          if (this.disposed) return
          continue
        }
        if (delivery.superseded || this.disposed) {
          this.dropHead(delivery)
          if (this.disposed) return
          continue
        }
        if (!delivery.started) {
          delivery.started = true
          this.active = delivery
          if (delivery.backlog && this.options.trimLeadingGraphics) {
            delivery.data = this.options.trimLeadingGraphics(delivery.data)
          }
          // An empty frame has nothing to reset for (an empty replay must
          // not blank a live pane) — but it still acknowledges below.
          if (delivery.reset && delivery.hadData) this.host.resetTerminal()
        }
        if (delivery.offset >= delivery.data.length) {
          this.finish(delivery)
          continue
        }
        const slice = delivery.data.subarray(delivery.offset, delivery.offset + this.sliceBytes)
        delivery.offset += slice.length
        this.host.feedKeys(slice)
        let callbackFired = false
        this.writing = true
        this.host.write(slice, () => {
          this.writing = false
          callbackFired = true
          if (!this.pumping) this.pump()
        })
        if (!callbackFired) return // async parse: the callback re-pumps
        if (this.disposed) return
        if (delivery.superseded) {
          this.dropHead(delivery)
          continue
        }
        if (delivery.offset >= delivery.data.length) {
          this.finish(delivery)
          continue
        }
        if (this.now() - turnStart >= this.budgetMs && this.hasMoreWork()) {
          this.pumping = false
          this.schedule(() => this.pump())
          return
        }
      }
    } finally {
      this.pumping = false
    }
  }

  private hasMoreWork(): boolean {
    return this.queue.some((d) => d.kind === 'barrier' || (!d.superseded && d.offset < d.data.length))
      || (this.active !== null && !this.active.superseded && this.active.offset < this.active.data.length)
  }

  private dropHead(delivery: QueuedItem): void {
    this.queue = this.queue.filter((d) => d !== delivery)
    if (this.active === delivery) this.active = null
  }

  private finish(delivery: QueuedDelivery): void {
    this.dropHead(delivery)
    if (delivery.superseded || this.disposed) return
    if (delivery.backlog && delivery.hadData) this.host.settle()
    if (delivery.generation !== undefined && delivery.deliveryId !== undefined) {
      this.options.onParsed?.(delivery.generation, delivery.deliveryId)
    }
  }
}
