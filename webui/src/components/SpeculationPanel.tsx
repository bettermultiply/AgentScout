import { useEffect, useState } from 'react'
import { useAppStore } from '../store'
import { BranchInspector } from './BranchInspector'
import { SchematicTree } from './SchematicTree'
import { SpeculationPanelHeader } from './SpeculationPanelHeader'
import { SpeculationTree } from './SpeculationTree'

export function SpeculationPanel() {
  const state = useAppStore((store) => store.state)
  const selectedTaskId = useAppStore((store) => store.selectedTaskId)
  const selectedBranchId = useAppStore((store) => store.selectedBranchId)
  const detailAnchor = useAppStore((store) => store.detailAnchor)
  const treeStyle = useAppStore((store) => store.treeStyle)
  const setPanelOpen = useAppStore((store) => store.setPanelOpen)
  const [zoom, setZoom] = useState(1)

  const task = selectedTaskId ? state.tasks[selectedTaskId] ?? null : null
  const activeBranchId = selectedBranchId ?? task?.authority ?? task?.branchOrder.at(-1) ?? null
  const activeBranch = activeBranchId && task ? task.branches[activeBranchId] ?? null : null
  const activeChance =
    activeBranch?.chanceId && task ? task.chances[activeBranch.chanceId] ?? null : null
  const totalBranches = task?.branchOrder.length ?? 0

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return
      const target = event.target
      if (
        target instanceof HTMLElement &&
        (target.tagName === 'TEXTAREA' ||
          target.tagName === 'INPUT' ||
          target.tagName === 'SELECT')
      ) {
        return
      }
      setPanelOpen(false)
    }
    window.addEventListener('keydown', onKeyDown)
    return () => window.removeEventListener('keydown', onKeyDown)
  }, [setPanelOpen])

  return (
    <aside className="speculation-panel" id="speculation-panel" aria-label="投机面板">
      <SpeculationPanelHeader
        onClose={() => setPanelOpen(false)}
        nodeCountText={totalBranches > 0 ? String(totalBranches) : ''}
        zoom={zoom}
        onZoomIn={() => setZoom((z) => Math.min(1.5, +(z + 0.1).toFixed(1)))}
        onZoomOut={() => setZoom((z) => Math.max(0.6, +(z - 0.1).toFixed(1)))}
        onZoomReset={() => setZoom(1)}
      />

      <div className="panel-split">
        <div className={`panel-tree-pane${activeBranch ? '' : ' panel-tree-full'}`}>
          {treeStyle === 'organic' ? (
            <div className="panel-tree-stage">
              <SpeculationTree task={task} />
            </div>
          ) : (
            <SchematicTree task={task} zoom={zoom} />
          )}
        </div>

        {task && activeBranch ? (
          <div className="panel-inspector-pane">
            <BranchInspector
              task={task}
              branch={activeBranch}
              chance={activeChance}
              anchor={detailAnchor}
            />
          </div>
        ) : null}
      </div>
    </aside>
  )
}
