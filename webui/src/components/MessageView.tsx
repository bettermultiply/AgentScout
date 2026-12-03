import { memo, useCallback, useEffect, useRef, useState } from 'react'
import {
  AlertCircle,
  Brain,
  Check,
  CheckCircle2,
  ChevronRight,
  Copy,
  FileCode2,
  Terminal,
  Wrench,
} from 'lucide-react'
import { formatJson } from '../format'
import type { ConversationMessage } from '../types'
import { MarkdownContent } from './MarkdownContent'

function roleLabel(role: string): string {
  switch (role) {
    case 'user':
      return '你'
    case 'assistant':
      return 'Agent'
    case 'toolResult':
      return '工具结果'
    case 'system':
      return '系统'
    default:
      return role || '消息'
  }
}

function partText(part: unknown): string {
  if (typeof part === 'string') return part
  if (part && typeof part === 'object' && 'text' in part) {
    const text = (part as { text?: unknown }).text
    return typeof text === 'string' ? text : ''
  }
  return ''
}

function extractPlainText(content: unknown): string {
  if (typeof content === 'string') return content
  if (!Array.isArray(content)) return ''
  return content
    .map((part) => {
      if (typeof part === 'string') return part
      if (part && typeof part === 'object') {
        const record = part as { type?: unknown; text?: unknown }
        if (record.type === 'text' && typeof record.text === 'string') {
          return record.text
        }
      }
      return ''
    })
    .filter(Boolean)
    .join('\n\n')
}

function summarizeToolArgs(args: unknown): string {
  if (!args || typeof args !== 'object') {
    if (typeof args === 'string' && args.trim()) {
      return args.trim().slice(0, 72)
    }
    return ''
  }
  const record = args as Record<string, unknown>
  const priorityKeys = ['command', 'cmd', 'path', 'file_path', 'filePath', 'query', 'url', 'pattern', 'prompt']
  for (const key of priorityKeys) {
    const val = record[key]
    if (typeof val === 'string' && val.trim()) {
      const single = val.trim().replace(/\s+/g, ' ')
      return single.length > 72 ? `${single.slice(0, 71)}…` : single
    }
  }
  const firstEntry = Object.entries(record).find(
    ([, val]) => typeof val === 'string' && val.trim().length > 0,
  )
  if (firstEntry) {
    const single = String(firstEntry[1]).trim().replace(/\s+/g, ' ')
    return `${firstEntry[0]}=${single.length > 60 ? `${single.slice(0, 59)}…` : single}`
  }
  return ''
}

function summarizeToolResult(content: unknown): { preview: string; lines: number; raw: string } {
  let raw = ''
  if (typeof content === 'string') {
    raw = content
  } else if (Array.isArray(content)) {
    const texts = content.map(partText).filter(Boolean)
    raw = texts.length > 0 ? texts.join('\n') : formatJson(content)
  } else if (content !== null && content !== undefined) {
    raw = formatJson(content)
  }
  const trimmed = raw.trim()
  if (!trimmed) return { preview: '（无输出）', lines: 0, raw: '' }
  const split = trimmed.split('\n')
  const firstLine = split[0].trim()
  const preview = firstLine.length > 84 ? `${firstLine.slice(0, 83)}…` : firstLine
  return { preview, lines: split.length, raw }
}

function toolIconFor(name: string | null) {
  const lower = (name ?? '').toLowerCase()
  if (lower.includes('bash') || lower.includes('shell') || lower.includes('exec') || lower.includes('run')) {
    return <Terminal size={13} />
  }
  if (lower.includes('read') || lower.includes('write') || lower.includes('edit') || lower.includes('file')) {
    return <FileCode2 size={13} />
  }
  return <Wrench size={13} />
}

function CopyTextButton({ text, label = '复制消息' }: { text: string; label?: string }) {
  const [copied, setCopied] = useState(false)
  if (!text.trim()) return null
  async function handleCopy() {
    try {
      await navigator.clipboard.writeText(text)
      setCopied(true)
      window.setTimeout(() => setCopied(false), 1600)
    } catch {
      // Ignore clipboard failures in restricted contexts.
    }
  }
  return (
    <button
      type="button"
      className="msg-copy-btn"
      onClick={() => void handleCopy()}
      aria-label={label}
      title={copied ? '已复制' : label}
    >
      {copied ? <Check size={13} /> : <Copy size={13} />}
    </button>
  )
}

function MessageParts({ content, isUser }: { content: unknown; isUser: boolean }) {
  if (typeof content === 'string') {
    return isUser ? (
      <div className="message-text">{content}</div>
    ) : (
      <MarkdownContent content={content} />
    )
  }
  if (!Array.isArray(content)) {
    return (
      <details className="part-disclosure">
        <summary>
          <ChevronRight size={13} className="part-chevron" />
          <span className="part-title">未展示的内容</span>
        </summary>
        <pre className="part-pre">{formatJson(content)}</pre>
      </details>
    )
  }
  if (content.length === 0) {
    return <div className="muted">（空内容）</div>
  }
  return (
    <div className="message-parts">
      {content.map((part, index) => {
        const type =
          part && typeof part === 'object' && 'type' in part
            ? String((part as { type?: unknown }).type)
            : ''
        if (type === 'text') {
          const text = partText(part)
          if (!text) return null
          return isUser ? (
            <div className="message-text" key={index}>
              {text}
            </div>
          ) : (
            <MarkdownContent key={index} content={text} />
          )
        }
        if (type === 'thinking') {
          const thinking =
            part && typeof part === 'object' && 'thinking' in part
              ? String((part as { thinking?: unknown }).thinking ?? '')
              : ''
          return (
            <details className="part-disclosure part-thinking" key={index}>
              <summary>
                <ChevronRight size={13} className="part-chevron" />
                <Brain size={13} className="part-icon" />
                <span className="part-title">思考过程</span>
              </summary>
              <div className="part-thinking-body">{thinking}</div>
            </details>
          )
        }
        if (type === 'toolCall') {
          const call = part as {
            name?: unknown
            arguments?: unknown
          }
          const callName = typeof call.name === 'string' ? call.name : 'tool'
          const preview = summarizeToolArgs(call.arguments)
          return (
            <details className="part-disclosure part-tool-call" key={index}>
              <summary>
                <ChevronRight size={13} className="part-chevron" />
                <span className="part-icon">{toolIconFor(callName)}</span>
                <code className="part-tool-name">{callName}</code>
                {preview ? <span className="part-preview">{preview}</span> : null}
              </summary>
              <pre className="part-pre">{formatJson(call.arguments)}</pre>
            </details>
          )
        }
        return (
          <details className="part-disclosure" key={index}>
            <summary>
              <ChevronRight size={13} className="part-chevron" />
              <span className="part-title">内容{type ? ` · ${type}` : ''}</span>
            </summary>
            <pre className="part-pre">{formatJson(part)}</pre>
          </details>
        )
      })}
    </div>
  )
}

export const MessageView = memo(function MessageView({ message }: { message: ConversationMessage }) {
  const role = typeof message.role === 'string' ? message.role : ''
  const pending = message.pending === true
  const toolName =
    typeof message.toolName === 'string' ? message.toolName : null
  const errorMessage =
    typeof message.errorMessage === 'string' ? message.errorMessage : null
  const isError = Boolean(errorMessage || message.isError === true)

  if (role === 'toolResult') {
    const summary = summarizeToolResult(message.content)
    return (
      <article className={`message message-toolResult${isError ? ' message-toolResult-error' : ''}`}>
        <details className="part-disclosure part-tool-result" open={isError}>
          <summary>
            <ChevronRight size={13} className="part-chevron" />
            <span className={`part-status-icon${isError ? ' is-error' : ' is-ok'}`}>
              {isError ? <AlertCircle size={13} /> : <CheckCircle2 size={13} />}
            </span>
            <code className="part-tool-name">{toolName || 'tool'}</code>
            <span className="part-preview">{errorMessage || summary.preview}</span>
            {summary.lines > 1 ? (
              <span className="part-meta">{summary.lines} 行</span>
            ) : null}
          </summary>
          {summary.raw ? <pre className="part-pre">{summary.raw}</pre> : null}
          {errorMessage ? <div className="message-error">{errorMessage}</div> : null}
        </details>
      </article>
    )
  }

  if (role === 'user') {
    const plain = extractPlainText(message.content)
    return (
      <article className={`message message-user${pending ? ' message-pending' : ''}`}>
        <div className="user-bubble-wrap">
          <div className="user-bubble">
            <MessageParts content={message.content} isUser />
            {pending ? <span className="message-status-inline">发送中…</span> : null}
          </div>
          <div className="message-actions">
            <CopyTextButton text={plain} />
          </div>
        </div>
      </article>
    )
  }

  if (role === 'system') {
    return (
      <article className="message message-system">
        <MessageParts content={message.content} isUser={false} />
      </article>
    )
  }

  const plain = extractPlainText(message.content)
  return (
    <article className={`message message-${role || 'assistant'}${pending ? ' message-pending' : ''}`}>
      <header className="message-head">
        <span className="agent-dot" aria-hidden="true" />
        <strong>{roleLabel(role)}</strong>
        {pending ? <span className="message-status">发送中</span> : null}
        {toolName ? <span className="message-tool">{toolName}</span> : null}
        <span className="message-head-spacer" />
        <div className="message-actions">
          <CopyTextButton text={plain} />
        </div>
      </header>
      <MessageParts content={message.content} isUser={false} />
      {errorMessage ? <div className="message-error">{errorMessage}</div> : null}
    </article>
  )
})

export function useStickyScroll(
  dependency: unknown,
  enabled: boolean,
): {
  ref: React.RefObject<HTMLDivElement | null>
  isAtBottom: boolean
  scrollToBottom: () => void
} {
  const ref = useRef<HTMLDivElement>(null)
  const stick = useRef(true)
  const [isAtBottom, setIsAtBottom] = useState(true)

  useEffect(() => {
    const element = ref.current
    if (!element) return
    const onScroll = () => {
      const atBottom =
        element.scrollHeight - element.scrollTop - element.clientHeight < 90
      stick.current = atBottom
      setIsAtBottom(atBottom)
    }
    element.addEventListener('scroll', onScroll, { passive: true })
    return () => element.removeEventListener('scroll', onScroll)
  }, [])

  useEffect(() => {
    const element = ref.current
    if (!element || !enabled || !stick.current) return
    element.scrollTop = element.scrollHeight
  }, [dependency, enabled])

  const scrollToBottom = useCallback(() => {
    const element = ref.current
    if (!element) return
    stick.current = true
    setIsAtBottom(true)
    element.scrollTo({ top: element.scrollHeight, behavior: 'smooth' })
  }, [])

  return { ref, isAtBottom, scrollToBottom }
}
