import { useEffect } from 'react'
import { ChatPane } from './components/ChatPane'
import { HistoryDrawer } from './components/HistoryDrawer'
import { SpeculationPanel } from './components/SpeculationPanel'
import { useAppStore } from './store'
import { NleMapPage } from './nleMap'
import { usePanelResize } from './usePanelResize'
import { useTreeTuning } from './useTreeTuning'

export function App() {
  if (window.location.pathname === '/map') return <NleMapPage />
  const historyOpen = useAppStore((store) => store.historyOpen)
  const panelOpen = useAppStore((store) => store.panelOpen)
  useTreeTuning()
  const start = useAppStore((store) => store.start)
  const stop = useAppStore((store) => store.stop)
  const setHistoryOpen = useAppStore((store) => store.setHistoryOpen)
  const setPanelOpen = useAppStore((store) => store.setPanelOpen)
  const panelResize = usePanelResize(panelOpen)

  useEffect(() => {
    void start()
    return () => stop()
  }, [start, stop])

  return (
    <div
      ref={panelResize.appRef}
      className={`app${historyOpen ? ' app-history-open' : ''}${panelOpen ? ' app-panel-open' : ''}${panelResize.resizing ? ' app-resizing' : ''}`}
      style={panelResize.style}
    >
      {historyOpen ? <HistoryDrawer /> : null}
      {historyOpen ? (
        <button
          type="button"
          className="history-scrim"
          aria-label="隐藏历史运行列表"
          onClick={() => setHistoryOpen(false)}
        />
      ) : null}
      <ChatPane />
      {panelOpen ? <div className="panel-resizer" {...panelResize.separatorProps} /> : null}
      {panelOpen ? <SpeculationPanel /> : null}
      {panelOpen ? (
        <button
          type="button"
          className="panel-scrim"
          aria-label="隐藏投机面板"
          onClick={() => setPanelOpen(false)}
        />
      ) : null}
    </div>
  )
}
