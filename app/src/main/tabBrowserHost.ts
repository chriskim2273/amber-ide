import { randomUUID } from 'node:crypto'
import { BrowserCapacity, navigationPolicyAllows, selectPreviewOrigin } from './tabBrowserPolicy'
import { createBrowserId, isOpaqueBrowserId, safeRestoreUrl, type BrowserId } from '../shared/tabBrowser'
import { BROWSER_RECOVERY_MAX, isRecoveryId, type RecoveryId } from '../shared/tabBrowserState'
import type { WsBrowser } from '../shared/workspaceFile'
import type { BrowserRecord, BrowserStateFile } from '../shared/tabBrowserState'
import { parseBrowserViewport, type BrowserViewportMode } from '../shared/browserViewport'
import type { BrowserAutomation, BrowserBinaryAttachment } from './browserAutomation'
import { isPointerInteraction, type BrowserInteraction, type BrowserToolAction } from './browserToolProtocol'
import { classifyInteraction, type InteractionClassification, type InteractionTargetMetadata } from './browserApproval'
import { ACTION_FAILED_NO_ROLLBACK, BrowserActionError, BrowserAutomationError, FRESH_SNAPSHOT_MESSAGE, type BrowserInteractionDiagnostics } from './browserErrors'
import { BrowserObservations } from './browserObservations'
import { remoteInputEvents, type RemoteInputEvent } from './remoteBrowserInput'

export type TabBrowserPageEvent =
  | { type: 'navigation-started' }
  | { type: 'navigation-committed'; url: string }
  | { type: 'navigation-in-page'; url: string }
  | { type: 'loading-stopped' }
  | { type: 'title'; title: string }
  | { type: 'focus'; focused: boolean }
  | { type: 'diagnostics'; consoleIssues: number; networkFailures: number }
  | { type: 'dialog'; dialogType: string; message: string; respond: (decision: { accept: boolean; promptText?: string }) => void }
  | { type: 'crashed'; reason: string }

function abortable<T>(promise: Promise<T>, signal: AbortSignal): Promise<T> {
  if (signal.aborted) return Promise.reject(new Error('ACTION_CANCELLED'))
  let onAbort: (() => void) | undefined
  const cancelled = new Promise<never>((_resolve, reject) => {
    onAbort = () => reject(new Error('ACTION_CANCELLED'))
    signal.addEventListener('abort', onAbort, { once: true })
  })
  return Promise.race([promise, cancelled]).finally(() => {
    if (onAbort) signal.removeEventListener('abort', onAbort)
  })
}

function adapterDispatched(error: unknown): boolean {
  return error instanceof BrowserAutomationError && error.dispatched
}

export interface TabBrowserPage {
  loadURL(url: string, signal?: AbortSignal): Promise<void>
  show(): void
  hide(): void
  stop(): void
  focus?(): void
  blur?(): void
  setBounds?(bounds: { x: number; y: number; width: number; height: number }): void
  captureFrame?(signal?: AbortSignal): Promise<BrowserBinaryAttachment>
  dispatchRemoteInput?(events: RemoteInputEvent[]): void
  automation?: BrowserAutomation
  destroy(): void
}
export interface TabBrowserPageFactory {
  create(id: BrowserId, onUserInput: () => void, onPageEvent: (event: TabBrowserPageEvent) => void, allowNavigation: (url: string) => boolean): TabBrowserPage
}
export interface BrowserRuntimeStatus extends Omit<BrowserRecord, 'viewportMode'> {
  viewportMode: BrowserViewportMode
  pageIncarnation: string; generation: number; loading: boolean; capacityWaiting?: boolean
  currentUrl: string; visible: boolean; focused: boolean; restoredAfterFreeze: boolean
  diagnostics: { consoleIssues: number; networkFailures: number }
}
export type TabBrowserHostEvent = { type: 'capacity-wait'; id: BrowserId; waiting: boolean } | { type: 'runtime'; id: BrowserId; status: BrowserRuntimeStatus } | { type: 'dialog-request'; id: BrowserId; pageIncarnation: string; dialogType: string; message: string; generation: number; respond: (decision: { accept: boolean; promptText?: string }) => void }
interface Runtime {
  page: TabBrowserPage; incarnation: string; generation: number; documentEpoch: number; loading: boolean; automationNavigationPending: boolean; visible: boolean
  currentUrl: string; focused: boolean; restoredAfterFreeze: boolean; diagnostics: { consoleIssues: number; networkFailures: number }
  pendingOperations: Set<symbol>; suppressEvents: boolean
}
export interface InteractionApprovalRequest { operation: BrowserInteraction; target: InteractionTargetMetadata; secondaryTarget?: InteractionTargetMetadata; classification: InteractionClassification; origin: string; pageIncarnation: string; generation: number }

export class TabBrowserHost {
  private readonly capacity = new BrowserCapacity(4)
  private readonly remoteFrames = new BrowserObservations()
  private readonly runtimes = new Map<BrowserId, Runtime>()
  /** Tombstones prevent a late adapter callback from reusing an old generation. */
  private readonly generationFloor = new Map<BrowserId, number>()
  private readonly capacityWaiting = new Set<BrowserId>()
  constructor(
    private readonly state: BrowserStateFile,
    private readonly pages: TabBrowserPageFactory,
    private readonly now = Date.now,
    private readonly randomBytes?: () => Uint8Array,
    private readonly onStateChange: () => void = () => {},
    private readonly onEvent: (event: TabBrowserHostEvent) => void = () => {},
  ) {
    // A persisted `live` bit cannot mean a renderer survived process death.
    // Restore records frozen and recreate a page only on explicit activation.
    for (const record of Object.values(this.state.records)) if (record) {
      // State files written before viewport modes existed have dimensions but
      // those dimensions never meant fixed emulation. Migrate them to the
      // presentation-only fit mode instead of inferring a fixed mode.
      record.viewportMode = record.viewportMode === 'fixed' ? 'fixed' : 'fit'
      record.lifecycle = 'frozen'
      if (record.mode === 'preview' && record.safeRestoreUrl !== 'about:blank' && !navigationPolicyAllows('preview', record.previewOrigins ?? [], record.safeRestoreUrl)) record.previewOrigins = selectPreviewOrigin(record.previewOrigins ?? [], record.safeRestoreUrl)
    }
  }

  private record(id: string): BrowserRecord {
    if (!isOpaqueBrowserId(id)) throw new Error('NO_BROWSER_FOR_TAB')
    const record = this.state.records[id]
    if (!record) throw new Error('NO_BROWSER_FOR_TAB')
    return record
  }

  private makeRuntime(id: BrowserId, restoredAfterFreeze = false): Runtime {
    let runtime!: Runtime
    const page = this.pages.create(
      id,
      () => {
        if (!runtime || this.runtimes.get(id) !== runtime) return
        runtime.generation += 1; runtime.page.automation?.invalidate(); this.onStateChange(); this.emitRuntime(id)
      },
      (event) => this.pageEvent(id, runtime, event),
      (url) => this.navigationAllowed(id, url),
    )
    runtime = { page, incarnation: randomUUID(), generation: this.generationFloor.get(id) ?? 0, documentEpoch: 0, loading: false, automationNavigationPending: false, visible: false,
      currentUrl: this.record(id).safeRestoreUrl, focused: false, restoredAfterFreeze, diagnostics: { consoleIssues: 0, networkFailures: 0 },
      pendingOperations: new Set<symbol>(), suppressEvents: false }
    this.runtimes.set(id, runtime)
    this.capacity.markLive(id, this.now())
    return runtime
  }

  private navigationAllowed(id: BrowserId, url: string): boolean {
    const record = this.state.records[id]
    return !!record && navigationPolicyAllows(record.mode, record.previewOrigins ?? [], url)
  }

  private pageEvent(id: BrowserId, runtime: Runtime, event: TabBrowserPageEvent): void {
    if (this.runtimes.get(id) !== runtime || runtime.suppressEvents) return
    const record = this.record(id)
    if (event.type === 'navigation-started') {
      runtime.documentEpoch += 1
      runtime.page.automation?.hideCursor?.()
      if (runtime.automationNavigationPending) runtime.automationNavigationPending = false
      else if (!runtime.loading) runtime.generation += 1
      runtime.page.automation?.invalidate()
      runtime.loading = true
    } else if (event.type === 'navigation-committed' || event.type === 'navigation-in-page') {
      runtime.documentEpoch += 1
      runtime.page.automation?.hideCursor?.()
      const currentUrl = event.url.slice(0, 8192)
      if (!this.navigationAllowed(id, currentUrl)) {
        this.runtimes.delete(id); runtime.suppressEvents = true; runtime.pendingOperations.clear(); runtime.page.automation?.invalidate()
        try { runtime.page.stop() } catch { /* page may already be gone */ }
        try { runtime.page.destroy() } catch { /* disposal is best effort */ }
        runtime.generation += 1; this.generationFloor.set(id, runtime.generation); this.capacity.markFrozen(id)
        record.lifecycle = 'frozen'; record.restoreError = 'Navigation blocked by browser mode'; record.stateRevision += 1
        this.onStateChange(); this.emitRuntime(id); return
      }
      if (event.type === 'navigation-in-page') { if (!runtime.loading) runtime.generation += 1; runtime.page.automation?.invalidate() }
      runtime.automationNavigationPending = false
      runtime.loading = false
      runtime.currentUrl = currentUrl
      record.safeRestoreUrl = safeRestoreUrl(currentUrl)
      record.lastUsedAt = this.now()
      record.stateRevision += 1
    } else if (event.type === 'loading-stopped') {
      runtime.automationNavigationPending = false
      runtime.loading = false
    } else if (event.type === 'title') {
      record.title = event.title.slice(0, 512)
      record.stateRevision += 1
    } else if (event.type === 'focus') {
      runtime.focused = event.focused
    } else if (event.type === 'diagnostics') {
      runtime.diagnostics = { consoleIssues: Math.max(0, Math.min(10_000, Math.floor(event.consoleIssues))), networkFailures: Math.max(0, Math.min(10_000, Math.floor(event.networkFailures))) }
    } else if (event.type === 'dialog') {
      runtime.generation += 1; runtime.page.automation?.invalidate()
      this.onEvent({ type: 'dialog-request', id, pageIncarnation: runtime.incarnation, dialogType: event.dialogType, message: event.message, generation: runtime.generation, respond: event.respond })
    } else {
      runtime.automationNavigationPending = false
      runtime.loading = false
      this.runtimes.delete(id); runtime.suppressEvents = true; runtime.pendingOperations.clear(); runtime.page.automation?.invalidate()
      runtime.generation += 1; this.generationFloor.set(id, runtime.generation)
      try { runtime.page.destroy() } catch { /* disposal is best effort */ }
      this.capacity.markFrozen(id)
      record.lifecycle = 'frozen'
      record.restoreError = `Page crashed: ${event.reason}`.slice(0, 1024)
      record.stateRevision += 1
    }
    this.onStateChange(); this.emitRuntime(id)
  }

  private emitRuntime(id: BrowserId): void {
    if (this.state.records[id]) this.onEvent({ type: 'runtime', id, status: this.status(id) })
  }

  async open(options: { visible: boolean }, signal?: AbortSignal, validate?: () => boolean | Promise<boolean>): Promise<{ status: BrowserRuntimeStatus; page: TabBrowserPage }> {
    const id = createBrowserId(this.randomBytes)
    const at = this.now()
    this.state.records[id] = {
      id, profileId: 'global', mode: 'browse', safeRestoreUrl: 'about:blank', title: '',
      viewport: { width: 1280, height: 800 }, viewportMode: 'fit', lifecycle: 'live', stateRevision: 1,
      lastUsedAt: at, lastFocusedAt: options.visible ? at : 0,
    }
    let activation: { freeze?: string }
    try {
      activation = await this.capacity.activateQueued(id, at, signal, (waiting) => this.capacityEvent(id, waiting))
      if (validate && !(await validate())) throw new Error('STALE_BROWSER_CONTEXT')
      if (signal?.aborted) throw new Error('ACTION_CANCELLED')
      if (activation.freeze) this.freezeAdmissionVictim(id, activation.freeze)
      const runtime = this.makeRuntime(id)
      if (options.visible) {
        for (const [otherId, other] of this.runtimes) if (otherId !== id) { if (other.visible) other.page.hide(); other.visible = false; this.capacity.protect(otherId, false) }
        runtime.page.show(); runtime.visible = true; this.capacity.protect(id, true)
      } else { runtime.page.hide(); runtime.visible = false }
      return { status: this.status(id), page: runtime.page }
    } catch (error) {
      this.capacity.rollbackActivation(id); delete this.state.records[id]; this.onStateChange(); throw error
    } finally { this.capacity.settleActivation(id) }
  }

  private capacityEvent(id: BrowserId, waiting: boolean): void {
    if (waiting) this.capacityWaiting.add(id); else this.capacityWaiting.delete(id)
    this.onEvent({ type: 'capacity-wait', id, waiting }); this.onStateChange()
  }

  /** Complete an admission even when its selected victim was removed while validation awaited. */
  private freezeAdmissionVictim(candidate: BrowserId, victim: string): void {
    // The candidate now owns the capacity slot. Mark that ownership before
    // touching the victim so any later rollback cannot recreate a page that has
    // already closed or crashed.
    this.capacity.markAdmissionVictimFrozen(candidate)
    if (!isOpaqueBrowserId(victim) || !this.state.records[victim]) return
    this.freeze(victim)
  }

  status(id: string): BrowserRuntimeStatus {
    const record = this.record(id)
    const runtime = this.runtimes.get(record.id)
    return { ...record, viewportMode: record.viewportMode === 'fixed' ? 'fixed' : 'fit', pageIncarnation: runtime?.incarnation ?? '', generation: runtime?.generation ?? this.generationFloor.get(record.id) ?? 0, loading: runtime?.loading ?? false,
      currentUrl: runtime?.currentUrl ?? record.safeRestoreUrl, visible: runtime?.visible ?? false, focused: runtime?.focused ?? false,
      restoredAfterFreeze: runtime?.restoredAfterFreeze ?? false, diagnostics: runtime?.diagnostics ?? { consoleIssues: 0, networkFailures: 0 },
      ...(this.capacityWaiting.has(record.id) ? { capacityWaiting: true } : {}) }
  }

  show(id: string, bounds?: { x: number; y: number; width: number; height: number }): BrowserRuntimeStatus {
    const record = this.record(id); const runtime = this.runtimes.get(record.id)
    if (!runtime) throw new Error('BROWSER_FROZEN')
    if (bounds) runtime.page.setBounds?.(bounds)
    for (const [otherId, other] of this.runtimes) if (otherId !== record.id) { if (other.visible) other.page.hide(); other.visible = false; this.capacity.protect(otherId, false) }
    runtime.page.show(); runtime.visible = true; this.capacity.protect(record.id, true)
    record.lastFocusedAt = this.now(); this.capacity.touch(record.id, record.lastFocusedAt)
    const status = this.status(record.id); this.emitRuntime(record.id); return status
  }

  hide(id: string): void {
    const record = this.record(id); const runtime = this.runtimes.get(record.id)
    // Repeated hides (surface revoke, tab switches, unmount) must not repeat
    // the native detach/cursor work once the page is already hidden.
    if (runtime && (runtime.visible || runtime.focused)) { runtime.page.hide(); runtime.page.automation?.hideCursor?.() }
    if (runtime) { runtime.visible = false; runtime.focused = false }
    this.capacity.protect(record.id, false); this.emitRuntime(record.id)
  }
  isVisible(id: string): boolean { return isOpaqueBrowserId(id) && this.runtimes.get(id)?.visible === true }

  async captureFrame(id: string, signal?: AbortSignal): Promise<BrowserBinaryAttachment> {
    const record = this.record(id)
    const runtime = this.runtimes.get(record.id)
    // A hidden page has no surface to capture: refuse instead of paying for a
    // capture the rail cannot show (the caller keeps its last frame). This
    // mirrors remoteInput, which already requires a visible page.
    if (!runtime || !runtime.visible) throw new Error('BROWSER_FROZEN')
    if (signal?.aborted) throw new Error('ACTION_CANCELLED')
    if (!runtime.page.captureFrame) throw new Error('BROWSER_FROZEN')
    const frame = await abortable(runtime.page.captureFrame(signal), signal ?? new AbortController().signal)
    const imageWidth = frame.width ?? 0
    const imageHeight = frame.height ?? 0
    if (imageWidth < 1 || imageHeight < 1) throw new Error('BROWSER_FROZEN')
    const view = 'viewport' in frame && frame.viewport && typeof frame.viewport === 'object'
      ? frame.viewport as { width?: number; height?: number }
      : undefined
    const observation = this.remoteFrames.issue({
      browserId: record.id,
      pageIncarnation: runtime.incarnation,
      generation: runtime.generation,
      documentEpoch: runtime.documentEpoch,
      imageWidth,
      imageHeight,
      viewport: {
        width: typeof view?.width === 'number' && view.width > 0 ? view.width : imageWidth,
        height: typeof view?.height === 'number' && view.height > 0 ? view.height : imageHeight,
        pageX: 0,
        pageY: 0,
      },
    })
    return { ...frame, browserId: record.id, pageIncarnation: runtime.incarnation, generation: runtime.generation, observation }
  }

  remoteInput(id: string, operation: BrowserInteraction): { dispatched: true; rollbackPossible: false } {
    const record = this.record(id)
    const runtime = this.runtimes.get(record.id)
    if (!runtime || !runtime.visible) throw new Error('BROWSER_FROZEN')
    if (!isPointerInteraction(operation)) throw new Error('INVALID_REQUEST')
    if (!runtime.page.dispatchRemoteInput) throw new Error('BROWSER_FROZEN')
    const observation = this.remoteFrames.resolveFrame(record.id, runtime.incarnation, operation.screenshotId)
    runtime.page.focus?.()
    runtime.page.dispatchRemoteInput(remoteInputEvents(observation, operation))
    runtime.focused = true
    this.emitRuntime(record.id)
    return { dispatched: true, rollbackPossible: false }
  }

  setMode(id: string, mode: 'preview' | 'browse', source: 'user' | 'broker' = 'user'): BrowserRuntimeStatus {
    if (source !== 'user') throw new Error('NAVIGATION_BLOCKED')
    const record = this.record(id), runtime = this.runtimes.get(record.id)
    if (mode === 'preview' && runtime?.currentUrl && runtime.currentUrl !== 'about:blank' && !navigationPolicyAllows('preview', record.previewOrigins ?? [], runtime.currentUrl)) record.previewOrigins = selectPreviewOrigin(record.previewOrigins ?? [], runtime.currentUrl)
    record.mode = mode; record.stateRevision += 1; this.onStateChange(); this.emitRuntime(record.id); return this.status(record.id)
  }

  focusPage(id: string): BrowserRuntimeStatus {
    const record = this.record(id), runtime = this.runtimes.get(record.id)
    if (!runtime || !runtime.visible) throw new Error('BROWSER_FROZEN')
    runtime.page.focus?.(); runtime.focused = true; record.lastFocusedAt = this.now(); this.capacity.touch(record.id, record.lastFocusedAt); this.emitRuntime(record.id); return this.status(record.id)
  }

  focusChrome(id: string): BrowserRuntimeStatus {
    const record = this.record(id), runtime = this.runtimes.get(record.id); runtime?.page.blur?.(); if (runtime) runtime.focused = false; this.emitRuntime(record.id); return this.status(record.id)
  }

  setBounds(id: string, bounds: { x: number; y: number; width: number; height: number }): void {
    if (![bounds.x, bounds.y, bounds.width, bounds.height].every(Number.isFinite) || bounds.width < 1 || bounds.height < 1) throw new Error('INVALID_BOUNDS')
    const record = this.record(id); this.runtimes.get(record.id)?.page.setBounds?.(bounds)
  }

  /** Clear fixed CDP emulation and let the native page follow its WebContentsView.
   * The fit command carries the same page lease as automation, so a resize from
   * an old rail cannot overwrite a newer fixed/fit choice. */
  async fitViewport(id: string, incarnation: string, generation: number, signal: AbortSignal): Promise<BrowserRuntimeStatus> {
    const record = this.record(id), runtime = this.runtimes.get(record.id)
    if (!runtime || runtime.incarnation !== incarnation || runtime.generation !== generation) throw new Error('STALE_GENERATION')
    if (signal.aborted) throw new Error('ACTION_CANCELLED')
    const pending = this.beginPending(runtime)
    this.capacity.protectFor(record.id, 'operation', true)
    try {
      await runtime.page.automation?.clearViewport?.(signal)
      if (this.runtimes.get(record.id) !== runtime || runtime.incarnation !== incarnation || runtime.generation !== generation) throw new Error('STALE_GENERATION')
      runtime.generation += 1
      record.viewportMode = 'fit'
      record.stateRevision += 1
      const status = this.status(record.id)
      this.onStateChange(); this.emitRuntime(record.id)
      return status
    } finally {
      this.endPending(runtime, pending)
      this.capacity.protectFor(record.id, 'operation', false)
    }
  }

  private beginPending(runtime: Runtime): symbol {
    const operation = Symbol('browser-operation')
    runtime.pendingOperations.add(operation)
    return operation
  }

  private endPending(runtime: Runtime, operation: symbol): void {
    runtime.pendingOperations.delete(operation)
    if (runtime.pendingOperations.size === 0) runtime.suppressEvents = false
  }

  /** True while the native adapter can still call back for this page. */
  hasPendingOperation(id: string, incarnation: string): boolean {
    if (!isOpaqueBrowserId(id)) return false
    const runtime = this.runtimes.get(id)
    return !!runtime && runtime.incarnation === incarnation && runtime.pendingOperations.size > 0
  }

  /** Detach a non-cooperative adapter before another command may use this id. */
  quarantine(id: string, incarnation: string): void {
    const record = this.record(id), runtime = this.runtimes.get(record.id)
    if (!runtime || runtime.incarnation !== incarnation) return
    // Remove the identity before destroying the page. Electron can synchronously
    // emit teardown events, and those events must see the tombstone.
    this.runtimes.delete(record.id)
    runtime.suppressEvents = true
    runtime.pendingOperations.clear()
    runtime.generation += 1
    this.generationFloor.set(record.id, runtime.generation)
    runtime.page.automation?.invalidate()
    try { runtime.page.stop() } catch { /* an already wedged WebContents is disposable */ }
    try { runtime.page.destroy() } catch { /* disposal is best effort */ }
    this.capacity.markFrozen(record.id)
    record.lifecycle = 'frozen'; record.restoreError = 'Browser operation isolated after cancellation'; record.stateRevision += 1
    this.onStateChange(); this.emitRuntime(record.id)
  }

  async navigate(id: string, url: string, incarnation: string, generation: number, signal?: AbortSignal, source: 'user' | 'broker' = 'user'): Promise<BrowserRuntimeStatus> {
    const record = this.record(id)
    const runtime = this.runtimes.get(record.id)
    if (!runtime || runtime.incarnation !== incarnation || runtime.generation !== generation) throw new Error('STALE_GENERATION')
    let parsed: URL
    try { parsed = new URL(url) } catch { throw new Error('NAVIGATION_BLOCKED') }
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') throw new Error('NAVIGATION_BLOCKED')
    const priorOrigins = record.previewOrigins ? [...record.previewOrigins] : undefined
    if (record.mode === 'preview' && !navigationPolicyAllows(record.mode, record.previewOrigins ?? [], parsed.href)) {
      if (source !== 'user') throw new Error('NAVIGATION_BLOCKED')
      record.previewOrigins = selectPreviewOrigin(record.previewOrigins ?? [], parsed.href)
    }
    if (!this.navigationAllowed(record.id, parsed.href)) throw new Error('NAVIGATION_BLOCKED')
    if (signal?.aborted) throw new Error('ACTION_CANCELLED')
    runtime.generation += 1
    const navigationGeneration = runtime.generation
    runtime.loading = true
    runtime.suppressEvents = false
    this.emitRuntime(record.id)
    const pending = this.beginPending(runtime)
    let load: Promise<void>
    try { load = runtime.page.loadURL(parsed.href, signal) } catch (error) { load = Promise.reject(error) }
    void load.then(() => this.endPending(runtime, pending), () => this.endPending(runtime, pending))
    let abort: (() => void) | undefined
    const cancelled = new Promise<never>((_resolve, reject) => {
      abort = () => { runtime.suppressEvents = true; try { runtime.page.stop() } catch { /* page may already be gone */ } reject(new Error('ACTION_CANCELLED')) }
      signal?.addEventListener('abort', abort, { once: true })
    })
    this.capacity.protectFor(record.id, 'operation', true)
    try { await (signal ? Promise.race([load, cancelled]) : load) }
    catch (error) { if (this.runtimes.get(record.id) === runtime) { if (priorOrigins) record.previewOrigins = priorOrigins; else delete record.previewOrigins }; throw error }
    finally {
      this.capacity.protectFor(record.id, 'operation', false)
      runtime.loading = false
      if (abort) signal?.removeEventListener('abort', abort)
    }
    if (this.runtimes.get(record.id) !== runtime || runtime.generation !== navigationGeneration) {
      if (this.runtimes.get(record.id) === runtime) { if (priorOrigins) record.previewOrigins = priorOrigins; else delete record.previewOrigins }
      throw new Error(this.runtimes.get(record.id) !== runtime ? 'NAVIGATION_BLOCKED' : 'ACTION_CANCELLED')
    }
    runtime.currentUrl = parsed.href.slice(0, 8192)
    record.safeRestoreUrl = safeRestoreUrl(parsed.href)
    record.lastUsedAt = this.now(); record.stateRevision += 1
    const status = this.status(record.id); this.onStateChange(); this.emitRuntime(record.id); return status
  }

  private noRollbackFailure(id: BrowserId, runtime: Runtime, diagnostics?: BrowserInteractionDiagnostics): BrowserActionError {
    const current = this.runtimes.get(id)
    return new BrowserActionError({
      code: ACTION_FAILED_NO_ROLLBACK,
      retryable: false,
      message: FRESH_SNAPSHOT_MESSAGE,
      pageIncarnation: current?.incarnation ?? runtime.incarnation,
      generation: current?.generation ?? this.generationFloor.get(id) ?? runtime.generation,
      snapshotHint: true,
      dispatched: true,
      ...(diagnostics ? { diagnostics } : {}),
    })
  }

  async runAutomation(id: string, action: BrowserToolAction, signal: AbortSignal, approve?: (request: InteractionApprovalRequest, signal: AbortSignal) => Promise<void>, controller?: string): Promise<unknown | BrowserBinaryAttachment> {
    const record = this.record(id)
    const runtime = this.runtimes.get(record.id)
    if (!runtime || !runtime.page.automation) throw new Error('BROWSER_FROZEN')
    if (runtime.incarnation !== action.pageIncarnation || runtime.generation !== action.expectedGeneration) throw new Error('STALE_GENERATION')
    if (signal.aborted) throw new Error('ACTION_CANCELLED')
    const automation = runtime.page.automation
    const lease = { browserId: record.id, pageIncarnation: runtime.incarnation, generation: runtime.generation, documentEpoch: runtime.documentEpoch, ...(controller ? { controller } : {}) }
    const documentEpoch = runtime.documentEpoch
    let result: unknown; let generationDelta = 0; let interactionDispatched = false; let interactionDispatchGeneration: number | undefined
    const pending = this.beginPending(runtime)
    this.capacity.protectFor(record.id, 'operation', true)
    try {
      if (action.type === 'snapshot') result = await automation.snapshot(lease, action.limits, signal)
      else if (action.type === 'find') result = automation.find(lease, action.snapshotId, action.query)
      else if (action.type === 'inspect') result = await automation.inspect(lease, action.target, signal)
      else if (action.type === 'screenshot') result = await automation.screenshot(lease, action.target, action.fullPage, signal)
      else if (action.type === 'console') result = automation.consoleSince(action.cursor, action.levels, action.limit)
      else if (action.type === 'network') result = automation.networkSince(action.cursor, action.limit, action.failedOnly)
      else if (action.type === 'wait') result = await automation.wait(lease, action.condition, action.timeoutMs, signal, () => this.runtimes.get(record.id) === runtime && runtime.generation === action.expectedGeneration)
      else if (action.type === 'interact') {
        const prepared = await automation.prepareInteraction(lease, action.operation, signal)
        if (signal.aborted) throw new Error('ACTION_CANCELLED')
        const classification = classifyInteraction(action.operation, prepared.target, prepared.secondaryTarget)
        if (classification.consequential) {
          if (!approve) throw new Error('APPROVAL_REQUIRED')
          await approve({ operation: action.operation, target: prepared.target, ...(prepared.secondaryTarget ? { secondaryTarget: prepared.secondaryTarget } : {}), classification, origin: new URL(record.safeRestoreUrl).origin, pageIncarnation: runtime.incarnation, generation: runtime.generation }, signal)
        }
        if (signal.aborted) throw new Error('ACTION_CANCELLED')
        if (this.runtimes.get(record.id) !== runtime || runtime.incarnation !== action.pageIncarnation || runtime.generation !== action.expectedGeneration) throw new Error('STALE_GENERATION')
        runtime.generation += 1; generationDelta = 1; interactionDispatchGeneration = runtime.generation; automation.invalidate()
        this.onStateChange(); this.emitRuntime(record.id)
        result = await automation.executeInteraction(prepared, signal, (dispatched, phase = 'dispatch') => this.runtimes.get(record.id) === runtime && runtime.incarnation === action.pageIncarnation
          && (phase !== 'dispatch' || runtime.documentEpoch === documentEpoch)
          && (dispatched || runtime.generation === interactionDispatchGeneration))
        interactionDispatched = typeof result === 'object' && result !== null && (result as { dispatched?: unknown }).dispatched === true
      } else if (action.type === 'reload' || action.type === 'history') {
        runtime.automationNavigationPending = true
        try { result = action.type === 'reload' ? automation.reload(action.ignoreCache) : automation.history(action.direction) }
        catch (error) { runtime.automationNavigationPending = false; throw error }
        if ((result as { accepted: boolean }).accepted) { runtime.generation += 1; generationDelta = 1 }
        else runtime.automationNavigationPending = false
      } else {
        const viewport = parseBrowserViewport(action.viewport); if (!viewport) throw new Error('INVALID_REQUEST')
        result = await automation.setViewport({ ...action.viewport, ...viewport }, signal)
        if (this.runtimes.get(record.id) !== runtime || runtime.incarnation !== action.pageIncarnation || runtime.generation !== action.expectedGeneration) throw new Error('STALE_GENERATION')
        runtime.generation += 1; generationDelta = 1
        // Explicit user/agent emulation is the fixed mode. A fit resize uses
        // fitViewport instead and therefore never overwrites these canonical
        // dimensions.
        record.viewportMode = 'fixed'; record.viewport = viewport; record.stateRevision += 1
      }
    } catch (error) {
      if (action.type === 'interact' && (interactionDispatched || adapterDispatched(error))) throw this.noRollbackFailure(record.id, runtime, error instanceof BrowserAutomationError ? error.diagnostics : undefined)
      throw error
    } finally {
      this.endPending(runtime, pending)
      this.capacity.protectFor(record.id, 'operation', false)
    }
    if (signal.aborted) {
      if (action.type === 'interact' && interactionDispatched) throw this.noRollbackFailure(record.id, runtime)
      throw new Error('ACTION_CANCELLED')
    }
    const expectedAfter = action.expectedGeneration + generationDelta
    const sameRuntime = this.runtimes.get(record.id) === runtime && runtime.incarnation === action.pageIncarnation
    if (!sameRuntime) {
      if (action.type === 'interact' && interactionDispatched) throw this.noRollbackFailure(record.id, runtime)
      throw new Error('STALE_GENERATION')
    }
    if (action.type !== 'interact' && runtime.generation !== expectedAfter) throw new Error('STALE_GENERATION')
    this.onStateChange(); this.emitRuntime(record.id)
    const context = { browserId: record.id, pageIncarnation: runtime.incarnation, generation: runtime.generation,
      ...(action.type === 'interact' ? { interleaved: runtime.generation !== interactionDispatchGeneration } : {}) }
    if (action.type === 'interact' && isPointerInteraction(action.operation) && action.operation.afterScreenshot) {
      const observationPending = this.beginPending(runtime)
      this.capacity.protectFor(record.id, 'operation', true)
      try {
        const capture = await automation.screenshot({ ...lease, generation: runtime.generation, documentEpoch: runtime.documentEpoch }, undefined, false, signal)
        if (signal.aborted || this.runtimes.get(record.id) !== runtime || runtime.generation !== context.generation) throw new Error('STALE_GENERATION')
        return { ...capture, ...(result as Record<string, unknown>), ...context, actionResult: { ...(result as Record<string, unknown>), ...context } }
      } catch {
        const current = this.runtimes.get(record.id)
        return { ...(result as Record<string, unknown>), ...context, ...(current ? { generation: current.generation, pageIncarnation: current.incarnation } : {}), observationError: 'POST_ACTION_OBSERVATION_UNAVAILABLE' }
      } finally {
        this.endPending(runtime, observationPending)
        this.capacity.protectFor(record.id, 'operation', false)
      }
    }
    if (typeof result === 'object' && result !== null) return { ...result, ...context }
    return { value: result, ...context }
  }

  stop(id: string, incarnation?: string, generation?: number): BrowserRuntimeStatus {
    const record = this.record(id)
    const runtime = this.runtimes.get(record.id)
    if (!runtime) throw new Error('BROWSER_FROZEN')
    if (incarnation !== undefined && (runtime.incarnation !== incarnation || runtime.generation !== generation)) throw new Error('STALE_GENERATION')
    runtime.page.stop()
    runtime.loading = false
    runtime.generation += 1
    const status = this.status(record.id); this.emitRuntime(record.id); return status
  }

  freeze(id: string): void {
    const record = this.record(id)
    const runtime = this.runtimes.get(record.id)
    this.runtimes.delete(record.id)
    if (runtime) {
      runtime.suppressEvents = true; runtime.pendingOperations.clear(); runtime.page.automation?.invalidate()
      runtime.generation += 1; this.generationFloor.set(record.id, runtime.generation)
      try { runtime.page.destroy() } catch { /* disposal is best effort */ }
    }
    this.capacity.markFrozen(record.id)
    record.lifecycle = 'frozen'; record.stateRevision += 1; this.onStateChange(); this.emitRuntime(record.id)
  }

  async thaw(id: string, signal?: AbortSignal, validate?: () => boolean | Promise<boolean>): Promise<BrowserRuntimeStatus> {
    const record = this.record(id)
    if (this.runtimes.has(record.id)) return this.status(record.id)
    let activation: { freeze?: string }
    let runtime: Runtime | undefined
    try {
      activation = await this.capacity.activateQueued(record.id, this.now(), signal, (waiting) => this.capacityEvent(record.id, waiting))
      if (validate && !(await validate())) throw new Error('STALE_BROWSER_CONTEXT')
      if (signal?.aborted) throw new Error('ACTION_CANCELLED')
      if (activation.freeze) this.freezeAdmissionVictim(record.id, activation.freeze)
      runtime = this.makeRuntime(record.id, true)
      record.lifecycle = 'live'; record.stateRevision += 1
      if (!this.navigationAllowed(record.id, record.safeRestoreUrl)) throw new Error('NAVIGATION_BLOCKED')
      // A persisted fixed blank page must be explicitly loaded again: the
      // freshly-created WebContentsView's implicit about:blank is not a safe
      // debugger target in Electron 43. Fit blank pages need no CDP restore.
      const restoreBlank = record.safeRestoreUrl === 'about:blank' && record.viewportMode === 'fixed'
      if (record.safeRestoreUrl !== 'about:blank' || restoreBlank) {
        const pending = this.beginPending(runtime)
        let load: Promise<void>
        try { load = runtime.page.loadURL(record.safeRestoreUrl, signal) } catch (error) { load = Promise.reject(error) }
        void load.then(() => this.endPending(runtime!, pending), () => this.endPending(runtime!, pending))
        await abortable(load, signal ?? new AbortController().signal)
      }
      if (runtime.page.automation) {
        const restore = record.viewportMode === 'fixed'
          ? runtime.page.automation.setViewport({ width: record.viewport.width, height: record.viewport.height }, signal ?? new AbortController().signal)
          : runtime.page.automation.clearViewport?.(signal ?? new AbortController().signal)
        if (restore) await abortable(Promise.resolve(restore), signal ?? new AbortController().signal)
      }
      delete record.restoreError; this.onStateChange(); this.emitRuntime(record.id)
      return this.status(record.id)
    } catch (error) {
      if (!runtime) { this.capacity.rollbackActivation(record.id); throw error }
      this.runtimes.delete(record.id); runtime.suppressEvents = true; runtime.pendingOperations.clear(); runtime.page.automation?.invalidate()
      runtime.generation += 1; this.generationFloor.set(record.id, runtime.generation)
      try { runtime.page.destroy() } catch { /* disposal is best effort */ }
      this.capacity.markFrozen(record.id)
      const code = signal?.aborted ? 'ACTION_CANCELLED' : error instanceof Error && error.message === 'NAVIGATION_BLOCKED' ? 'NAVIGATION_BLOCKED' : 'BROWSER_RESTORE_FAILED'
      record.lifecycle = 'frozen'; record.restoreError = code === 'NAVIGATION_BLOCKED' ? 'Navigation blocked by browser mode' : code === 'ACTION_CANCELLED' ? 'Browser restore cancelled' : 'Browser restore failed'
      record.stateRevision += 1; this.onStateChange(); this.emitRuntime(record.id)
      throw new Error(code)
    } finally { this.capacity.settleActivation(record.id) }
  }

  revokePi(id: string): void {
    const record = this.record(id), runtime = this.runtimes.get(record.id)
    if (runtime) { runtime.generation += 1; runtime.page.automation?.invalidate(); runtime.page.automation?.hideCursor?.(); this.emitRuntime(record.id) }
  }

  protectApproval(id: string, protectedValue: boolean): void {
    const record = this.record(id); const runtime = this.runtimes.get(record.id)
    this.capacity.protectFor(record.id, 'approval', protectedValue)
    if (runtime?.visible) { if (protectedValue) runtime.page.hide(); else runtime.page.show() }
  }

  recoveryItems(): { id: RecoveryId; workspace: number; tab: number; safeRestoreUrl: string }[] {
    return this.state.migrationRecovery.map((item) => ({ ...item }))
  }

  private recoveryIndex(id: string): number {
    if (!isRecoveryId(id)) throw new Error('NO_RECOVERY_ITEM')
    const index = this.state.migrationRecovery.findIndex((item) => item.id === id)
    if (index < 0) throw new Error('NO_RECOVERY_ITEM')
    return index
  }

  deleteRecovery(id: RecoveryId): void {
    const index = this.recoveryIndex(id)
    this.state.migrationRecovery.splice(index, 1); this.onStateChange()
  }

  attachRecovery(recoveryId: RecoveryId, id: BrowserId): BrowserRuntimeStatus {
    const index = this.recoveryIndex(recoveryId), item = this.state.migrationRecovery[index]!
    const status = this.importFrozen(id, { mode: 'browse', safeRestoreUrl: item.safeRestoreUrl, viewportMode: 'fit' })
    this.state.migrationRecovery.splice(index, 1); this.onStateChange()
    return status
  }

  /** Reconcile the host with a browser-association transaction already committed to disk. */
  syncCommittedBrowser(recoveryId: RecoveryId, committed: BrowserRecord): BrowserRuntimeStatus {
    if (!isOpaqueBrowserId(committed.id)) throw new Error('BROWSER_ID_COLLISION')
    const current = this.state.records[committed.id]
    const committedMode = committed.viewportMode === 'fixed' ? 'fixed' : 'fit'
    if (current && (current.profileId !== committed.profileId || current.mode !== committed.mode || current.safeRestoreUrl !== committed.safeRestoreUrl
      || current.viewport.width !== committed.viewport.width || current.viewport.height !== committed.viewport.height
      || (current.viewportMode === 'fixed' ? 'fixed' : 'fit') !== committedMode)) throw new Error('BROWSER_ID_COLLISION')
    let changed = false
    if (!current) {
      const record = structuredClone(committed); record.viewportMode = committedMode; record.lifecycle = 'frozen'
      this.state.records[record.id] = record; changed = true
    }
    const recoveryIndex = this.state.migrationRecovery.findIndex((item) => item.id === recoveryId)
    if (recoveryIndex >= 0) { this.state.migrationRecovery.splice(recoveryIndex, 1); changed = true }
    if (changed) this.onStateChange()
    return this.status(committed.id)
  }

  importWorkspace(entries: { id: BrowserId; browser: WsBrowser }[], recovery: { id: RecoveryId; ws: number; tab: number; browser: WsBrowser }[]): BrowserRuntimeStatus[] {
    if (entries.some((entry) => this.state.records[entry.id])) throw new Error('BROWSER_ID_COLLISION')
    if (this.state.migrationRecovery.length + recovery.length > BROWSER_RECOVERY_MAX) throw new Error('BROWSER_RECOVERY_LIMIT')
    const recoveryIds = new Set(this.state.migrationRecovery.map((item) => item.id))
    for (const item of recovery) {
      if (!isRecoveryId(item.id) || recoveryIds.has(item.id)) throw new Error('BROWSER_RECOVERY_ID_COLLISION')
      recoveryIds.add(item.id)
    }
    const statuses = entries.map((entry) => this.importFrozen(entry.id, entry.browser))
    this.state.migrationRecovery.push(...recovery.map((item) => ({ id: item.id, workspace: item.ws, tab: item.tab, safeRestoreUrl: safeRestoreUrl(item.browser.safeRestoreUrl) })))
    this.onStateChange()
    return statuses
  }

  importFrozen(id: BrowserId, browser: WsBrowser): BrowserRuntimeStatus {
    if (this.state.records[id]) throw new Error('BROWSER_ID_COLLISION')
    const at = this.now(), restoreUrl = safeRestoreUrl(browser.safeRestoreUrl), viewport = parseBrowserViewport(browser.viewport ?? { width: 1280, height: 800 })
    if (!viewport) throw new Error('INVALID_REQUEST')
    const previewOrigins = browser.mode === 'preview' && restoreUrl !== 'about:blank' && !navigationPolicyAllows('preview', [], restoreUrl) ? selectPreviewOrigin([], restoreUrl) : undefined
    this.state.records[id] = {
      id, profileId: 'global', mode: browser.mode, safeRestoreUrl: restoreUrl, title: '',
      viewport, viewportMode: browser.viewportMode === 'fixed' ? 'fixed' : 'fit', ...(previewOrigins ? { previewOrigins } : {}), lifecycle: 'frozen', stateRevision: 1,
      lastUsedAt: at, lastFocusedAt: 0,
    }
    this.onStateChange()
    return this.status(id)
  }

  close(id: string): void {
    const record = this.record(id)
    this.capacity.cancel(record.id)
    const runtime = this.runtimes.get(record.id)
    // Same teardown as freeze(): tombstone the runtime BEFORE destroying the
    // page so a synchronous or late adapter callback cannot reuse the old
    // generation, drop owned pending operations, and invalidate automation.
    this.runtimes.delete(record.id)
    if (runtime) {
      runtime.suppressEvents = true; runtime.pendingOperations.clear(); runtime.page.automation?.invalidate()
      runtime.generation += 1; this.generationFloor.set(record.id, runtime.generation)
      try { runtime.page.destroy() } catch { /* disposal is best effort */ }
    }
    this.capacity.markFrozen(record.id)
    delete this.state.records[record.id]
  }

  /** Current renderer-capacity membership; used to prove admission compensation. */
  liveIds(): string[] { return this.capacity.liveIds() }

  pendingLoadCount(): number {
    let count = 0
    for (const runtime of this.runtimes.values()) if (runtime.loading) count += 1
    return count
  }

  freezeAll(): void {
    for (const id of [...this.runtimes.keys()]) this.freeze(id)
  }

  workspaceSnapshot(): Record<string, { mode: 'preview' | 'browse'; viewportMode: BrowserViewportMode; safeRestoreUrl: string; viewport: { width: number; height: number } }> {
    const out: Record<string, { mode: 'preview' | 'browse'; viewportMode: BrowserViewportMode; safeRestoreUrl: string; viewport: { width: number; height: number } }> = {}
    for (const record of Object.values(this.state.records)) {
      if (!record) continue
      out[record.id] = { mode: record.mode, viewportMode: record.viewportMode === 'fixed' ? 'fixed' : 'fit', safeRestoreUrl: record.safeRestoreUrl, viewport: { ...record.viewport } }
    }
    return out
  }

  snapshot(): BrowserStateFile { return structuredClone(this.state) }
}
