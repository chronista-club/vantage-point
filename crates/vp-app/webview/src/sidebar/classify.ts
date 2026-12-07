import type { RepoPaneState } from '../generated/RepoPaneState'

/** Rust daemon_wire.rs の RepoStatus::is_alive と一致させる。 */
const RUNNING_STATES: ReadonlySet<string> = new Set(['starting', 'running', 'stopping'])

export function isRunningProcess(proc: RepoPaneState): boolean {
  return proc.state != null && RUNNING_STATES.has(proc.state)
}
