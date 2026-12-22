import type { Register } from 'claude-code'

// `pools-rs bridge` starts `claude -p --plugin-dir <this folder>` with one JSON prompt on stdin:
//   { "agentPoolsBridge": 1, "sessionId": "...", "text": "..." }
// The hook sends the text with $.session.send and drops the prompt, so no model runs.
// Any other prompt passes through untouched.
export const register: Register = on => {
  on('prompt.submit', async ($, e, next) => {
    const request = parse(e.text)
    if (!request) return next(e)

    const sent = await $.session.send({ to: { sessionId: request.sessionId }, text: request.text })
    return { drop: `agent-pools-bridge:${JSON.stringify(sent)}` }
  }).catch(($, e, next) => (next.called ? next(e) : { drop: 'agent-pools-bridge:{"isDelivered":false,"reason":"the sender hook failed"}' }))
}

function parse(text: string): { sessionId: string; text: string } | undefined {
  try {
    const value = JSON.parse(text)
    return value?.agentPoolsBridge === 1 && typeof value.sessionId === 'string' && typeof value.text === 'string' ? value : undefined
  } catch {
    return undefined
  }
}
