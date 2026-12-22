import type {
  Conversation,
  CreateRunPayload,
  PoliciesResponse,
  HistoryRunsResponse,
  Request,
  StateEventSet,
} from './types'

async function readError(response: Response): Promise<string> {
  const text = (await response.text()).trim()
  return text || `HTTP ${response.status}`
}

export async function fetchPolicies(): Promise<PoliciesResponse> {
  const response = await fetch('/api/policies', {
    headers: { Accept: 'application/json' },
  })
  if (!response.ok) throw new Error(`读取 Policy 列表失败：${await readError(response)}`)
  return (await response.json()) as PoliciesResponse
}

export async function fetchRuns(): Promise<HistoryRunsResponse> {
  const response = await fetch('/api/runs', {
    headers: { Accept: 'application/json' },
  })
  if (!response.ok) throw new Error(`读取会话列表失败：${await readError(response)}`)
  return (await response.json()) as HistoryRunsResponse
}

export async function createRun(payload: CreateRunPayload = {}): Promise<{ run_id: string }> {
  const response = await fetch('/api/runs', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(payload),
  })
  if (!response.ok) throw new Error(`新建会话失败：${await readError(response)}`)
  return (await response.json()) as { run_id: string }
}

export async function fetchRunStateEventSet(
  runId: string,
  taskId?: string | null,
): Promise<StateEventSet> {
  const query = taskId ? `?task_id=${encodeURIComponent(taskId)}` : ''
  const response = await fetch(
    `/api/runs/${encodeURIComponent(runId)}/state-event-set${query}`,
    { headers: { Accept: 'application/json' } },
  )
  if (!response.ok) throw new Error(`读取运行状态失败：${await readError(response)}`)
  return (await response.json()) as StateEventSet
}

export async function fetchRunConversation(
  runId: string,
  branchId: string,
  signal?: AbortSignal,
): Promise<Conversation> {
  const response = await fetch(
    `/api/runs/${encodeURIComponent(runId)}/branches/${encodeURIComponent(branchId)}/conversation`,
    { headers: { Accept: 'application/json' }, signal },
  )
  if (!response.ok) throw new Error(`读取对话失败：${await readError(response)}`)
  return (await response.json()) as Conversation
}

export async function sendRunRequest(
  runId: string,
  request: Request,
): Promise<{ queued: boolean; resumed: boolean }> {
  const response = await fetch(
    `/api/runs/${encodeURIComponent(runId)}/request`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(request),
    },
  )
  if (!response.ok) throw new Error(await readError(response))
  return (await response.json()) as { queued: boolean; resumed: boolean }
}

export function runEventStreamUrl(runId: string, after: number): string {
  return `/api/runs/${encodeURIComponent(runId)}/events?after=${encodeURIComponent(String(after))}`
}
