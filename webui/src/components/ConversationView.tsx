import { ArrowDown, ChevronRight } from 'lucide-react'
import type { ConversationMessage } from '../types'
import type { ConversationEntry } from '../useConversation'
import { MarkdownContent } from './MarkdownContent'
import { MessageView, useStickyScroll } from './MessageView'

function stableMessageKey(message: ConversationMessage, index: number): string {
  const value = message.id ?? message.timestamp ?? message.ts ?? message.message_id
  if (typeof value === 'string' || typeof value === 'number') {
    return `${index}:${String(value)}`
  }
  const role = typeof message.role === 'string' ? message.role : 'm'
  const tool = typeof message.toolName === 'string' ? message.toolName : ''
  const size = typeof message.content === 'string'
    ? message.content.length
    : Array.isArray(message.content)
      ? message.content.length
      : 0
  return `${index}:${role}:${tool}:${size}`
}

interface Props {
  entry: ConversationEntry
  variant: 'main' | 'detail'
  emptyText: string
  pendingMessages?: ConversationMessage[]
  activity?: string | null
}

export function ConversationView({
  entry,
  variant,
  emptyText,
  pendingMessages = [],
  activity = null,
}: Props) {
  const data = entry.data
  const { ref: scrollRef, isAtBottom, scrollToBottom } = useStickyScroll(
    `${data?.inherited.length ?? 0}:${data?.messages.length ?? 0}:${data?.streaming.length ?? 0}:${pendingMessages.length}:${activity ?? ''}`,
    variant === 'main',
  )

  if (entry.status === 'loading' && !data) {
    return (
      <div className={variant === 'main' ? 'conversation-stage' : ''}>
        <div className={variant === 'main' ? 'conversation-scroll' : ''}>
          <div className="conversation-column">
            <div className="skeleton-stack" aria-label="正在读取对话">
              <span />
              <span />
              <span />
            </div>
            {pendingMessages.map((message, index) => (
              <MessageView key={`pending-loading-${index}`} message={message} />
            ))}
          </div>
        </div>
      </div>
    )
  }

  if (!data) {
    return (
      <div className={variant === 'main' ? 'conversation-stage' : ''}>
        <div className={variant === 'main' ? 'conversation-scroll' : ''}>
          <div className="conversation-column">
            {entry.status === 'error'
              ? <div className="inline-error">{entry.error ?? '读取对话失败'}</div>
              : <div className="muted conversation-empty">{emptyText}</div>}
            {pendingMessages.map((message, index) => (
              <MessageView key={`pending-empty-${index}`} message={message} />
            ))}
          </div>
        </div>
      </div>
    )
  }

  const messages = [...data.inherited, ...data.messages]
  const renderedMessages = []
  for (let index = 0; index < messages.length;) {
    const message = messages[index]
    const key = stableMessageKey(message, index)
    if (message.ascoutOrigin !== 'salvage') {
      renderedMessages.push(<MessageView key={key} message={message} />)
      index++
      continue
    }

    const start = index
    let count = 0
    do {
      const item = messages[index++]
      // Each salvaged tool call is paired with a result; count the result only.
      if (item.role !== 'assistant' || !Array.isArray(item.content) || !item.content.some(part => part?.type === 'toolCall')) {
        count++
      }
    } while (messages[index]?.ascoutOrigin === 'salvage')
    renderedMessages.push(
      <details className="salvage-group" key={`salvage-${key}`}>
        <summary>
          <ChevronRight size={12} className="part-chevron" aria-hidden="true" />
          <span>已吸收 {count} 条后台上下文</span>
        </summary>
        <div className="salvage-group-messages">
          {messages.slice(start, index).map((item, offset) => (
            <MessageView key={stableMessageKey(item, start + offset)} message={item} />
          ))}
        </div>
      </details>,
    )
  }

  const hasContent = messages.length > 0 || Boolean(data.streaming) || pendingMessages.length > 0

  const content = (
    <div className={variant === 'main' ? 'conversation-column' : 'conversation-inline-inner'}>
      {entry.status === 'error' ? (
        <div className="inline-error">{entry.error ?? '读取对话失败'}</div>
      ) : null}

      {renderedMessages}

      {pendingMessages.map((message, index) => (
        <MessageView key={`pending-${index}`} message={message} />
      ))}

      {data.streaming ? (
        <article className="message message-assistant message-streaming">
          <header className="message-head">
            <span className="agent-dot agent-dot-live" aria-hidden="true" />
            <strong>Agent</strong>
            <span className="message-status">生成中</span>
          </header>
          <MarkdownContent content={data.streaming} streaming />
        </article>
      ) : null}

      {activity && variant === 'main' ? (
        <div className="activity-inline" role="status">
          <span className="activity-pulse" aria-hidden="true" />
          <span>{activity}</span>
        </div>
      ) : null}

      {!hasContent && !activity ? (
        <div className="muted conversation-empty">{emptyText}</div>
      ) : null}
    </div>
  )

  if (variant !== 'main') {
    return (
      <div ref={scrollRef} className="conversation-inline">
        {content}
      </div>
    )
  }

  return (
    <div className="conversation-stage">
      <div ref={scrollRef} className="conversation-scroll">
        {content}
      </div>
      {!isAtBottom && hasContent ? (
        <button
          type="button"
          className="scroll-bottom-btn"
          onClick={scrollToBottom}
          aria-label="回到底部"
          title="回到底部"
        >
          <ArrowDown size={15} />
          <span>回到底部</span>
        </button>
      ) : null}
    </div>
  )
}
