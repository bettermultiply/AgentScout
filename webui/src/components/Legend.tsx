import { useEffect, useRef, useState } from 'react'
import { HelpCircle } from 'lucide-react'

function BranchSwatch({ className }: { className: string }) {
  return (
    <svg className={`legend-svg ${className}`} width="22" height="14" viewBox="0 0 22 14" aria-hidden="true">
      <path d="M2 11 C7 9, 13 5, 20 3" fill="none" stroke="currentColor" strokeWidth="3.2" strokeLinecap="round" />
    </svg>
  )
}

function LeafSwatch({ className, hollow = false }: { className: string; hollow?: boolean }) {
  return (
    <svg className={`legend-svg ${className}`} width="18" height="14" viewBox="0 0 18 14" aria-hidden="true">
      <path
        d="M2 10 C6 2, 13 2, 16 4 C13 11, 7 12, 2 10 Z"
        fill={hollow ? 'none' : 'currentColor'}
        stroke="currentColor"
        strokeWidth={hollow ? '1.4' : '0.8'}
        strokeLinejoin="round"
      />
    </svg>
  )
}

function TwigSwatch() {
  return (
    <svg className="legend-svg legend-color-authority" width="22" height="14" viewBox="0 0 22 14" aria-hidden="true">
      <path d="M2 11 Q10 4 19 4" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" />
      <circle cx="19" cy="4" r="2.2" fill="currentColor" />
    </svg>
  )
}

function ChanceSwatch({ folded = false }: { folded?: boolean }) {
  return (
    <svg className="legend-svg legend-color-chance" width="16" height="14" viewBox="0 0 16 14" aria-hidden="true">
      <circle
        cx="8"
        cy="7"
        r={folded ? '4' : '3.8'}
        fill={folded ? 'currentColor' : 'var(--surface)'}
        stroke="currentColor"
        strokeWidth="1.6"
      />
    </svg>
  )
}

export function Legend() {
  const [open, setOpen] = useState(false)
  const ref = useRef<HTMLDivElement>(null)

  useEffect(() => {
    if (!open) return
    const onPointerDown = (event: MouseEvent) => {
      if (ref.current && !ref.current.contains(event.target as Node)) {
        setOpen(false)
      }
    }
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') setOpen(false)
    }
    document.addEventListener('mousedown', onPointerDown)
    window.addEventListener('keydown', onKeyDown)
    return () => {
      document.removeEventListener('mousedown', onPointerDown)
      window.removeEventListener('keydown', onKeyDown)
    }
  }, [open])

  return (
    <div className="legend" ref={ref}>
      <button
        type="button"
        className={`toolbar-chip legend-trigger${open ? ' active' : ''}`}
        aria-expanded={open}
        onClick={() => setOpen((value) => !value)}
      >
        <HelpCircle size={12} />
        <span>图例</span>
      </button>

      {open ? (
        <div className="legend-body" role="dialog" aria-label="投机树图例">
          <div className="legend-group">
            <div className="legend-heading">枝干</div>
            <div className="legend-grid">
              <div className="legend-item">
                <BranchSwatch className="legend-color-authority" />
                <span>当前权威</span>
              </div>
              <div className="legend-item">
                <BranchSwatch className="legend-color-finished" />
                <span>历史权威</span>
              </div>
              <div className="legend-item">
                <BranchSwatch className="legend-color-candidate" />
                <span>投机候选</span>
              </div>
              <div className="legend-item">
                <BranchSwatch className="legend-color-abandoned" />
                <span>未采纳</span>
              </div>
            </div>
          </div>

          <div className="legend-group">
            <div className="legend-heading">叶茎与叶片</div>
            <div className="legend-grid">
              <div className="legend-item">
                <TwigSwatch />
                <span>模型调用</span>
              </div>
              <div className="legend-item">
                <LeafSwatch className="legend-color-leaf-ok" />
                <span>工具成功</span>
              </div>
              <div className="legend-item">
                <LeafSwatch className="legend-color-leaf-fail" />
                <span>工具失败</span>
              </div>
              <div className="legend-item">
                <LeafSwatch className="legend-color-abandoned" hollow />
                <span>已取消</span>
              </div>
              <div className="legend-item">
                <LeafSwatch className="legend-color-timeout" hollow />
                <span>超时</span>
              </div>
            </div>
          </div>

          <div className="legend-group">
            <div className="legend-heading">分叉点</div>
            <div className="legend-grid">
              <div className="legend-item">
                <ChanceSwatch />
                <span>Chance</span>
              </div>
              <div className="legend-item">
                <ChanceSwatch folded />
                <span>已折叠子树</span>
              </div>
            </div>
          </div>

          <div className="legend-foot">
            <span>左键查看详情 / 展开</span>
            <span>右键折叠旁支</span>
          </div>
        </div>
      ) : null}
    </div>
  )
}
