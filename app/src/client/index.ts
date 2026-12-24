import { resolveSocketPath } from '../shared/socketPath'
import { Connection, SendRefusalNotifier, sendRefusalOrigin } from './connection'
import { changesSessions, startDesktopSessionSync } from './desktopSync'
import { Router, type PortLike } from './router'
import { handleDaemonCommand, type DaemonCommand } from './commands'
import { IsolatedDumpClient } from './dumpBacklog'
import type { Frame } from '../shared/proto'

const socketPath = resolveSocketPath(process.env)
const conn = new Connection(socketPath)
let controlPort: Electron.MessagePortMain | null = null
// A frame Connection.send refuses (saturated/no socket/write failure) is
// dropped, never queued or replayed — surface that loss to the renderer as
// a rate-bounded Error on the control port instead of swallowing it. The
// sink reads `controlPort` live (a replaced port never strands a report)
// and swallows post failures: reporting must not kill the utility process.
const sendRefusals = new SendRefusalNotifier((msg) => {
  try {
    controlPort?.postMessage({ frame: { type: 'control', msg: { kind: 'Error', msg } } })
  } catch (err) {
    console.warn('amber: failed to post send-refusal error to renderer:', err)
  }
})
const router = new Router(conn, { onSendRefused: (origin) => sendRefusals.notify(origin) })
// The same refusal reporting for sends that bypass the router (renderer
// control commands, desktop session sync): wrap the connection so an
// explicit `false` becomes a visible, rate-bounded Error. Router traffic
// uses the real connection above and its own callback — no double report.
const reportingConn = {
  send: (f: Frame): boolean => {
    let accepted: boolean
    try {
      accepted = conn.send(f) !== false
    } catch (err) {
      console.warn('amber: connection send threw; treating frame as refused:', err)
      accepted = false
    }
    if (!accepted) sendRefusals.notify(sendRefusalOrigin(f))
    return accepted
  },
}
// Dump replies ride dedicated per-request sockets (never the shared control
// connection), tagged by request id; the sink is the same control port the
// shared frames use, read live so a replaced port never strands a reply.
const dumps = new IsolatedDumpClient(socketPath, () => controlPort)
let stopSessionSync: (() => void) | null = null

conn.on('frame', (f: Frame) => {
  if (changesSessions(f)) reportingConn.send({ type: 'control', msg: { kind: 'ListSessionsDetailed' } })
  // Pi semantic payloads have dedicated per-pane ports. Do not duplicate large
  // message/tool events onto the window-global control channel.
  if (f.type === 'control' && f.msg.kind !== 'PiEvent' && f.msg.kind !== 'PiBridgeStatus') {
    controlPort?.postMessage({ frame: f })
  }
  // A scrollback dump now arrives on its own BINARY tag (no JSON numeric array
  // on the wire), but the renderer's dump-correlation path is unchanged: hand it
  // over in the shape it already matches on. This hop is a MessagePort, so the
  // bytes ride structured clone — no serialisation either way.
  else if (f.type === 'backlog') {
    controlPort?.postMessage({ frame: { type: 'control', msg: { kind: 'Backlog', name: f.session, data: f.bytes } } })
  }
})
conn.on('open', () => {
  controlPort?.postMessage({ status: 'connected' })
  stopSessionSync?.()
  stopSessionSync = startDesktopSessionSync(reportingConn)
  router.reattachAll()
})
conn.on('close', () => {
  stopSessionSync?.()
  stopSessionSync = null
  controlPort?.postMessage({ status: 'disconnected' })
})

process.parentPort.on('message', (event) => {
  const msg = event.data as
    | { kind: 'control' }
    | { kind: 'pane'; session: string }
    | { kind: 'pane-close'; session: string }
    | { kind: 'suspend-panes' }
    | { kind: 'pi-pane'; session: string }
    | { kind: 'pi-pane-close'; session: string }
  // Lifecycle messages carry no port; hidden renderers release their views.
  if (msg.kind === 'pane-close') { router.detach(msg.session); return }
  if (msg.kind === 'pi-pane-close') { router.closePi(msg.session); return }
  if (msg.kind === 'suspend-panes') { router.detachAll(); return }
  const [port] = event.ports
  if (!port) return
  if (msg.kind === 'control') {
    controlPort = port
    port.on('message', (e) => {
      const cmd = e.data as DaemonCommand
      handleDaemonCommand(reportingConn, cmd, dumps)
    })
    port.start()
    conn.connect()
  } else if (msg.kind === 'pi-pane') {
    router.attachPi(msg.session, port as unknown as PortLike)
  } else {
    // MessagePortMain matches PortLike structurally (postMessage/on/start).
    router.attach(msg.session, port as unknown as PortLike)
  }
})
