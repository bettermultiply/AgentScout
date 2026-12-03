import { X } from 'lucide-react'
import { shortId } from '../format'

export function SpeculationPanelHeader({
  onClose,
  taskId,
}: {
  onClose: () => void
  taskId: string | null
}) {
  return (
    <header className="panel-header">
      <div className="panel-header-title">
        <h2>投机树</h2>
        {taskId ? (
          <code className="panel-task-chip" title={`任务 ${taskId}`}>
            {shortId(taskId)}
          </code>
        ) : null}
      </div>
      <button
        type="button"
        className="icon-button"
        onClick={onClose}
        aria-label="隐藏投机面板"
        title="隐藏 (Esc)"
      >
        <X size={15} />
      </button>
    </header>
  )
}
