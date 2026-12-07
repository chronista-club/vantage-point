import { createSignal } from 'solid-js'

const addSubOpenRegistry = new Map<string, (open: boolean) => void>()

export function registerAddSubOpenSetter(
  repoPath: string,
  setter: (open: boolean) => void,
): () => void {
  addSubOpenRegistry.set(repoPath, setter)
  return () => {
    if (addSubOpenRegistry.get(repoPath) === setter) {
      addSubOpenRegistry.delete(repoPath)
    }
  }
}

export function openAddSubFor(repoPath: string): boolean {
  const setter = addSubOpenRegistry.get(repoPath)
  if (!setter) return false
  setter(true)
  return true
}

export const [deleteHintVisible, setDeleteHintVisible] = createSignal(false)
export const [deleteHintLabel, setDeleteHintLabel] = createSignal('')

export const [laneSelectHintVisible, setLaneSelectHintVisible] = createSignal(false)
export const [laneSelectHintLabel, setLaneSelectHintLabel] = createSignal('')

export const [captureHintVisible, setCaptureHintVisible] = createSignal(false)
export const [captureHintLabel, setCaptureHintLabel] = createSignal('')
