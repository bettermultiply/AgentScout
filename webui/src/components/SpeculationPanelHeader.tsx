import { X } from 'lucide-react'
import { useAppStore } from '../store'

export function SpeculationPanelHeader({
  onClose,
  nodeCountText,
  zoom,
  onZoomIn,
  onZoomOut,
  onZoomReset,
}: {
  onClose: () => void
  nodeCountText: string
  zoom: number
  onZoomIn: () => void
  onZoomOut: () => void
  onZoomReset: () => void
}) {
  const treeStyle = useAppStore((store) => store.treeStyle)
  const setTreeStyle = useAppStore((store) => store.setTreeStyle)

  return (
    <header className="panel-header">
      <div className="panel-header-title">
        <span className="panel-kicker">SPECULATION TREE</span>
        {nodeCountText ? <span className="panel-node-count">{nodeCountText}</span> : null}
      </div>

      <div className="panel-header-controls">
        <div className="style-switch" role="group" aria-label="投机树风格">
          <button
            type="button"
            className={`style-switch-btn${treeStyle === 'schematic' ? ' active' : ''}`}
            onClick={() => setTreeStyle('schematic')}
          >
            工程图
          </button>
          <button
            type="button"
            className={`style-switch-btn${treeStyle === 'organic' ? ' active' : ''}`}
            onClick={() => setTreeStyle('organic')}
          >
            植物树
          </button>
        </div>

        {treeStyle === 'schematic' ? (
          <div className="header-zoom" role="group" aria-label="缩放">
            <button type="button" className="zoom-btn" onClick={onZoomOut} title="缩小">
              -
            </button>
            <button type="button" className="zoom-btn zoom-val" onClick={onZoomReset} title="重置缩放">
              {Math.round(zoom * 100)}%
            </button>
            <button type="button" className="zoom-btn" onClick={onZoomIn} title="放大">
              +
            </button>
          </div>
        ) : null}

        <button
          type="button"
          className="runs-icon-btn"
          onClick={onClose}
          aria-label="隐藏投机面板"
          title="隐藏 (Esc)"
        >
          <X size={13} />
        </button>
      </div>
    </header>
  )
}
