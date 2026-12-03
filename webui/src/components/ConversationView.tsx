import { ArrowDown } from 'lucide-react'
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

  if (entry.status === 'error' && !data) {
    return (
      <div className={variant === 'main' ? 'conversation-stage' : ''}>
        <div className={variant === 'main' ? 'conversation-scroll' : ''}>
          <div className="conversation-column">
            <div className="inline-error">{entry.error ?? '读取对话失败'}</div>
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
            <div className="muted conversation-empty">{emptyText}</div>
            {pendingMessages.map((message, index) => (
              <MessageView key={`pending-empty-${index}`} message={message} />
            ))}
          </div>
        </div>
      </div>
    )
  }

  const hasContent =
    data.inherited.length > 0 ||
    data.messages.length > 0 ||
    Boolean(data.streaming) ||
    pendingMessages.length > 0

  const content = (
    <div className={variant === 'main' ? 'conversation-column' : 'conversation-inline-inner'}>
      {entry.status === 'error' ? (
        <div className="inline-error">{entry.error ?? '读取对话失败'}</div>
      ) : null}

      {data.inherited.map((message, index) => (
        <MessageView
          key={`inherited-${stableMessageKey(message, index)}`}
          message={message}
        />
      ))}

      {data.messages.map((message, index) => (
        <MessageView
          key={`message-${stableMessageKey(message, index)}`}
          message={message}
        />
      ))}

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
