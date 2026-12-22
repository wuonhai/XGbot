import { Conversation, buildResolutions, canReconcile, canResume, readEvents, userText, active } from './events.mjs'
import { $, el, button, icon } from './dom.mjs'
import { toast, transcript, showTrace, showRecovery, usageLabel, guardLabel } from './view.mjs'
import { title, playback, demoTurns } from './demo.mjs'

const input = $('#prompt'), send = $('#send'), scroll = $('#scroll'), dialog = $('dialog')
const render = transcript($('#messages'), scroll, decide)
const smallScreen = matchMedia('(max-width: 760px)')
const pending = new Map()
const drafts = new Map()
let sessions = [], tools = [], health = {}, level, policy = 'write'
let current, trace = false, pinned = true, creating = false
let frame, poll, traceTimer, waitingSince, traceRequest = 0
const levels = { off: '关闭', minimal: '最低', low: '低', medium: '中', high: '高', xhigh: '极高', max: '最大' }
const policies = { write: '写入前确认', all: '逐次确认' }
const defaults = ['write', 'edit', 'bash', 'zsh', 'powershell', 'shell', 'tool_hub']
function confirmation() {
  const required = tools.filter(t => policy === 'all' || t.requires_confirmation).map(t => t.name)
  return [...new Set([...defaults, ...required])]
}
const path = s => '/sessions/' + encodeURIComponent(s.id)
const newChat = () => ({ chat: new Conversation(), title: '新会话' })
const nameOf = s => s.name || userText(s.firstMessage || '').slice(0, 38) || '未命名会话'
const blocked = ({ run, inbox }) => ['failed', 'interrupted', 'incomplete', 'paused'].includes(run?.status)
  || !!run?.needsReview?.length || (run?.status === 'aborted' && inbox.length > 0)

async function request(url, body, key, method) {
  const init = method || body !== undefined ? {
    method: method || 'POST',
    ...(body !== undefined && { body: JSON.stringify(body) }),
    headers: {
      ...(body !== undefined && { 'Content-Type': 'application/json' }),
      ...(key && { 'Idempotency-Key': key }),
    },
  } : {}
  const response = await fetch(url, init)
  if (!response.ok) {
    const data = await response.json().catch(() => ({}))
    const err = Error(data.error || '请求失败 ' + response.status)
    err.status = response.status
    throw err
  }
  return response.headers.get('Content-Type')?.includes('text/event-stream') ? response.body : response.json()
}

for (const node of document.querySelectorAll('[data-icon]')) {
  node.prepend(icon(node.dataset.icon))
  if (node.ariaLabel) node.title = node.ariaLabel
}

function modal(name, ...nodes) {
  $('dialog h2').textContent = name
  $('#dialogBody').replaceChildren(...nodes)
  dialog.showModal()
}
$('dialog .icon').onclick = () => dialog.close()
dialog.onclose = () => { if (!dialog.open) $('#dialogBody').replaceChildren() }
dialog.onclick = e => { if (e.target === dialog) dialog.close() }

function sidebar(open) {
  document.body.classList.toggle(smallScreen.matches ? 'drawer' : 'collapsed', open === smallScreen.matches)
  $('#sidebar').inert = !open
  if (smallScreen.matches && open) $('#new').focus()
}
$('#shade').onclick = () => sidebar(false)
$('#sidebar .fold').onclick = () => sidebar(false)
$('header .fold').onclick = () => sidebar(true)
smallScreen.onchange = () => {
  document.body.classList.remove('drawer', 'collapsed')
  sidebar(!smallScreen.matches)
}
smallScreen.onchange()
document.addEventListener('keydown', e => {
  if (e.key === 'Escape' && !dialog.open && smallScreen.matches) sidebar(false)
})
$('#folder').onclick = () => {
  const list = $('#sessions')
  list.hidden = !list.hidden
  $('#folder').ariaExpanded = String(!list.hidden)
}

function confirmDeleteSession(item) {
  const name = nameOf(item)
  const box = el('div', 'confirmDelete')
  box.append(el('p', '', `确定永久删除会话「${name}」及其执行日志？此操作不可撤销。`))
  const actions = el('div', 'actions')
  actions.append(
    button('取消', () => dialog.close()),
    button('删除会话', async () => {
      try {
        await request('/sessions/' + encodeURIComponent(item.id), undefined, undefined, 'DELETE')
        drafts.delete(item.id)
        pending.delete(item.id)
        dialog.close()
        if (current?.id === item.id) start()
        await refresh()
        toast('会话已删除')
      } catch (e) { toast(e.message) }
    }, 'danger'),
  )
  box.append(actions)
  modal('删除会话', box)
}

function sessionList(root, query = '', allowDelete = root.id === 'sessions') {
  root.replaceChildren()
  for (const item of sessions) {
    const name = nameOf(item)
    if (!name.toLowerCase().includes(query.toLowerCase())) continue
    const b = button('', () => openSession(item.id), 'session')
    const time = new Date(item.modified)
    const days = Math.floor((Date.now() - time) / 86400000)
    const label = days > 0 ? days + ' 天' : time.toLocaleTimeString('zh-CN', { hour: '2-digit', minute: '2-digit' })
    b.append(el('span', '', name), el('small', '', pending.has(item.id) ? '运行中' : label))
    b.classList.toggle('selected', item.id === current?.id)
    b.title = name
    if (allowDelete) {
      const row = el('div', 'sessionRow')
      const del = button('', e => { e.stopPropagation(); confirmDeleteSession(item) }, 'icon sessionDel', 'trash')
      del.ariaLabel = del.title = '删除会话'
      row.append(b, del)
      root.append(row)
    } else {
      root.append(b)
    }
  }
  if (!root.childElementCount) root.append(el('div', 'empty', query ? '没有匹配的会话' : '暂无会话'))
}
async function refresh() {
  try {
    sessions = await request('/sessions')
    sessionList($('#sessions'))
  } catch (e) { toast(e.message) }
}
$('#refresh').onclick = refresh
$('#search').onclick = () => {
  const search = el('input')
  search.placeholder = '按会话名称搜索'
  search.type = 'search'
  const list = el('div')
  search.oninput = () => sessionList(list, search.value)
  search.oninput()
  modal('搜索会话', search, list)
  search.focus()
}
$('#tools').onclick = () => {
  const list = el('div', 'toolList')
  const approval = current.confirm ?? confirmation()
  for (const tool of tools) {
    const item = el('details')
    const head = el('summary', '', tool.name)
    if (tool.requires_confirmation || approval.includes(tool.name)) head.append(el('small', 'tag', '需审批'))
    item.append(head, el('p', '', tool.description))
    list.append(item)
  }
  if (!tools.length) list.textContent = '服务端未列出可用工具'
  modal('服务端工具', list)
}
async function openMemories() {
  const search = el('input')
  search.type = 'search'
  search.placeholder = '按关键词检索长期记忆'
  const list = el('div', 'memoryList')
  async function load(q = '') {
    list.replaceChildren(el('p', 'empty', '加载中…'))
    try {
      const items = await request('/memories?q=' + encodeURIComponent(q) + '&limit=50')
      list.replaceChildren()
      if (!items.length) {
        list.append(el('p', 'empty', q ? '没有匹配的记忆条目' : '暂无长期记忆（可在对话中发送「记住：键=值」）'))
        return
      }
      for (const item of items) {
        const card = el('div', 'memoryCard')
        const head = el('div', 'memoryHead')
        head.append(el('strong', '', item.key), el('small', '', `${item.source} · v${item.revision}`))
        const val = el('input')
        val.value = item.value
        val.maxLength = 300
        const actions = el('div', 'actions')
        actions.append(
          button('保存修改', async () => {
            const next = val.value.trim()
            if (!next) return toast('记忆内容不能为空')
            try {
              await request('/memories/' + encodeURIComponent(item.key), { revision: item.revision, value: next }, undefined, 'PUT')
              toast('记忆已更新')
              await load(search.value.trim())
            } catch (e) { toast(e.message) }
          }),
          button('遗忘', async () => {
            try {
              await request('/memories/' + encodeURIComponent(item.key), { revision: item.revision }, undefined, 'DELETE')
              toast('已移除记忆')
              await load(search.value.trim())
            } catch (e) { toast(e.message) }
          }, 'danger'),
        )
        card.append(head, val, actions)
        list.append(card)
      }
    } catch (e) {
      list.replaceChildren(el('p', 'empty', e.status === 404 ? '当前未启用长期记忆（启动 pi-server 时附加 --memory 开启）' : e.message))
    }
  }
  let timer
  search.oninput = () => {
    clearTimeout(timer)
    timer = setTimeout(() => load(search.value.trim()), 180)
  }
  modal('长期记忆', search, list)
  await load()
}
$('#memories').onclick = openMemories
$('#outline').onclick = () => {
  const list = el('div')
  const prompts = render.questions()
  const search = el('input')
  search.type = 'search'
  search.placeholder = '搜索本次会话'
  function page(offset = 0) {
    const query = search.value.trim().toLowerCase()
    const matches = query ? prompts.filter(p => p.text.toLowerCase().includes(query)) : prompts
    list.replaceChildren()
    if (offset) list.append(button('上一页', () => page(offset - 100), 'page'))
    for (const { text, index } of matches.slice(offset, offset + 100)) {
      list.append(button(text.slice(0, 120), () => {
        dialog.close()
        toggleTrace(false)
        pinned = false
        render.jump(index)
        $('#bottom').hidden = false
      }, 'session'))
    }
    if (!matches.length) list.append(el('p', 'empty', '没有匹配的消息'))
    if (matches.length > offset + 100) list.append(button('下一页', () => page(offset + 100), 'page'))
    dialog.scrollTop = 0
  }
  search.oninput = () => page()
  page()
  modal('会话目录', search, list)
}

function options(name, items, selected, change) {
  const list = el('div')
  const locked = Boolean(current.id) || creating
  for (const [id, label] of Object.entries(items)) {
    const b = button(label, () => { change(id); dialog.close(); controls() }, 'option')
    b.disabled = locked
    if (id === selected) b.append(icon('check'))
    list.append(b)
  }
  if (locked) list.append(el('p', 'empty', '当前会话的设置已固定，可在新会话中更改。'))
  modal(name, list)
}
$('#model').onclick = () => options((current.model || health.model) + ' · 思考强度', levels, current.level ?? level, v => level = v)
$('#permissions').onclick = () => {
  if (current.id) {
    modal('需要审批的工具', el('p', '', current.confirm?.join('、') || '沿用服务端设置'))
  } else options('工具审批', policies, policy, v => policy = v)
}
$('#attach').onclick = () => $('#file').click()
$('#file').onchange = async e => {
  const file = e.target.files[0]
  if (!file) return
  e.target.value = ''
  if (file.size > 100 * 1024) return toast('请选择 100 KB 以内的文本文件')
  const session = current
  try {
    const text = await file.text()
    if (session !== current) return
    if (text.includes('\0')) return toast('请选择文本文件')
    input.setRangeText('\n' + file.name + '\n```\n' + text + '\n```\n', input.selectionStart, input.selectionEnd, 'end')
    input.oninput()
    input.focus()
  } catch { toast('无法读取文件') }
}

function bottom() {
  pinned = true
  if (!trace && !render.atEnd) render.sync(current, true)
  scroll.scrollTop = scroll.scrollHeight
  $('#bottom').hidden = true
}
$('#bottom').onclick = bottom
$('#messages').onclick = e => {
  if (e.target.closest('.line[aria-expanded=true], summary')) {
    pinned = scroll.scrollHeight <= scroll.clientHeight
    $('#bottom').hidden = pinned
  }
}
scroll.onscroll = () => {
  if (!trace) render.onScroll()
  pinned = (trace || render.atEnd) && scroll.scrollHeight - scroll.scrollTop - scroll.clientHeight < 48
  $('#bottom').hidden = pinned
}
new ResizeObserver(() => { if (pinned) bottom() }).observe($('#chat'))

function controls() {
  const { id, busy, loading, demo, model, chat, stopping } = current
  const stop = busy && !demo
  const action = stop ? 'stop' : 'up'
  if (!send.firstChild.classList.contains(action)) send.replaceChildren(icon(action))
  send.ariaLabel = send.title = stop ? '停止生成' : '发送消息'
  const correcting = !busy && chat.run?.endReason === 'loop_guard' && canResume(chat.run)
  send.disabled = !!(loading || current.unavailable || creating || stopping || (!stop && (current.sending || !input.value.trim() || (blocked(chat) && !correcting))))
  $('#resume').disabled = !!current.sending
  input.placeholder = correcting ? '输入新指令，回车继续当前任务' : stop ? '补充指令，回车调整当前任务' : demo ? '发消息开始真实会话' : '发消息或描述任务'
  $('#queueActions').hidden = !stop || !input.value.trim() || stopping || chat.run?.status !== 'running'
  $('#interrupt').disabled = !!(current.sending || chat.run?.pauseRequested)
  $('#steer').disabled = $('#followUp').disabled = !!current.sending
  $('#permissions span').textContent = id ? '工具审批' : policies[policy]
  $('#model span').textContent = model || health.model || '默认模型'
  $('#model small').textContent = levels[current.level ?? level] || ''
  const run = chat.run
  $('#pause').hidden = !stop || run?.status !== 'running'
  $('#pause').disabled = !!(current.pausing || stopping || run?.pauseRequested)
  $('#pause').textContent = run?.pauseRequested ? '收尾中' : '暂停'
  $('#budget').hidden = !!(busy || loading || creating || blocked(chat))
  $('#budget').textContent = current.budget ? '预算已设置' : '运行预算'
  $('#meter span').textContent = run?.usage ? usageLabel(run) : run ? run.turn + ' 轮 ' + run.step + ' 步' : '新会话'
}
input.oninput = () => {
  input.style.height = 'auto'
  input.style.height = input.scrollHeight + 'px'
  controls()
}
input.onkeydown = e => {
  if (e.key === 'Enter' && !e.shiftKey && !e.isComposing && e.keyCode !== 229) {
    e.preventDefault()
    if (!current.busy || current.demo) $('#composer').requestSubmit()
    else if (!$('#queueActions').hidden) $('#steer').click()
  }
}

function paint() {
  const { chat, busy, loading, demo, stopping } = current
  const { rows, run } = chat
  render.sync(current, pinned)
  showRecovery(chat)
  $('#welcome').hidden = Boolean(busy || loading || rows.length || chat.error || run)
  $('#outline').disabled = !chat.hasUser
  $('#replay').hidden = !demo
  $('#replay').lastChild.textContent = busy ? '停止演示' : '重新播放'
  const waiting = loading || stopping || run?.pauseRequested || run?.retry || (busy && !chat.blocks.some(r => r.live)
    && !Array.from(chat.calls.values()).some(r => active(r.state)))
  if (waiting && !waitingSince) waitingSince = Date.now()
  if (!waiting) waitingSince = null
  $('#status').hidden = !waiting
  if (waiting) updateStatus()
  const notice = $('#notice')
  notice.hidden = !!(busy || (!chat.error && !blocked(chat) && !canResume(run)))
  const review = run?.needsReview?.length
  const truncated = run?.status === 'incomplete'
  const partial = run?.status === 'failed' && run.stopReason === 'error'
    && chat.outputs.some(o => o.turn === run.turn && o.step === run.step && o.attempt === run.attempt && o.status === 'failed')
  const reason = review ? '工具结果待核实，请先核实外部副作用后再恢复继续。'
    : truncated ? '回答已达到输出上限。可以接着写，或用相同输入重新生成这一步。'
    : run?.status === 'paused' ? pauseLabel(run)
    : run?.status === 'aborted' ? '已停止生成' : '任务中断'
  $('#notice div').textContent = review ? reason : partial
    ? '中断前的回答已单独保留。继续时会使用原输入重新生成这一步。' + (chat.error || '')
    : (chat.error || reason)
  $('#resume').hidden = demo || !canResume(run)
  $('#resume').lastChild.textContent = truncated ? '继续生成' : partial ? '重新生成这一步'
    : run?.endReason === 'budget_exhausted' ? '追加预算并继续' : '从断点继续'
  $('#reconcile').hidden = demo || !canReconcile(run)
  $('#regenerate').hidden = demo || !truncated || !canResume(run)
  controls()
}
function updateStatus() {
  if (!waitingSince) return
  const seconds = Math.floor((Date.now() - waitingSince) / 1000)
  const label = current.loading ? '正在载入会话' : current.stopping ? '正在停止'
    : current.chat.run?.pauseRequested ? '正在等待已启动的操作完成'
    : current.chat.run?.retry ? '模型请求失败，等待重试' : '正在等待模型响应'
  $('#status').textContent = label + (seconds ? ' · ' + seconds + ' 秒' : '')
}
setInterval(updateStatus, 1000)

function schedule() {
  if (!frame) frame = requestAnimationFrame(() => { frame = 0; paint() })
}

async function updateTrace() {
  clearTimeout(traceTimer)
  traceTimer = null
  if (!trace) return
  const version = ++traceRequest
  const s = current
  try {
    const turns = s.demo ? demoTurns(s.chat) : s.id ? await request(path(s) + '/turns') : []
    if (version === traceRequest && s === current) showTrace(turns, s.chat.outputs)
  } catch (e) { if (s === current) toast(e.message) }
}
function toggleTrace(on) {
  trace = on
  $('#chat').hidden = on
  $('#trace').hidden = !on
  $('#chatTab').ariaPressed = String(!on)
  $('#traceTab').ariaPressed = String(on)
  if (on) updateTrace()
  else bottom()
}
$('#chatTab').onclick = () => toggleTrace(false)
$('#traceTab').onclick = () => toggleTrace(true)

function select(s) {
  clearTimeout(poll)
  current?.decision?.('reject')
  waitingSince = null
  if (current?.id) {
    if (input.value) drafts.set(current.id, input.value)
    else drafts.delete(current.id)
  }
  if (dialog.open) dialog.close()
  if (smallScreen.matches) sidebar(false)
  current = s
  $('h1').textContent = s.title
  document.title = s.title + ' · XGbot'
  $('#demo').classList.toggle('selected', !!s.demo)
  $('#sample').hidden = !s.demo
  input.value = drafts.get(s.id) || ''
  input.oninput()
  sessionList($('#sessions'))
  paint()
  toggleTrace(false)
  history.replaceState(null, '', s.demo ? '#demo' : s.id ? '#session/' + encodeURIComponent(s.id) : location.pathname)
}

async function sync(s) {
  try {
    const data = await request(path(s))
    if (s !== current) return
    s.chat = Conversation.restore(data)
    s.busy = !s.chat.ended
    s.level = data.thinkingLevel
    s.model = data.model.id
    s.confirm = data.confirm_tools
    s.unavailable = false
    s.loading = false
    s.stopping = false
    paint()
    if (trace) updateTrace()
    if (s.busy) poll = setTimeout(() => sync(s), 1500)
  } catch (e) {
    if (s !== current) return
    s.busy = false
    s.loading = false
    s.chat.error = '会话同步失败，请重新打开会话。' + e.message
    s.unavailable = true
    paint()
  }
}
function openSession(id) {
  if (pending.has(id)) return select(pending.get(id))
  const item = sessions.find(s => s.id === id)
  const s = { ...newChat(), id, title: item ? nameOf(item) : '会话', loading: true }
  select(s)
  sync(s)
}

function start() {
  select(newChat())
  input.focus()
}
$('#new').onclick = $('#create').onclick = start

function receive(s, type, data) {
  s.chat.event(type, data)
  if (s !== current) return
  if (type === 'approval_required') {
    if (trace) toggleTrace(false)
    pinned = true
    requestAnimationFrame(bottom)
  }
  if (trace && !traceTimer && !type.startsWith('message_')) traceTimer = setTimeout(updateTrace, 180)
  schedule()
}

async function play() {
  const s = { ...newChat(), title, demo: true, busy: true }
  select(s)
  const events = playback()
  let next = events.next()
  while (!next.done) {
    const [delay, type, data] = next.value
    if (delay) await new Promise(resolve => setTimeout(resolve, delay))
    if (current !== s || !s.busy) return
    receive(s, type, data)
    if (type === 'approval_required') {
      const decision = await new Promise(resolve => { s.decision = resolve })
      s.decision = null
      if (current !== s || !s.busy) return
      next = events.next(decision)
    } else next = events.next()
  }
  s.busy = false
  paint()
}
$('#demo').onclick = $('#watch').onclick = play
$('#replay').onclick = () => {
  if (!current.busy) return play()
  current.decision?.('reject')
  current.busy = false
  current.chat.finish(null)
  paint()
  if (trace) updateTrace()
}

async function decide(row, decision) {
  const s = current
  if (s.demo) return s.decision?.(decision)
  const approval_id = row.approvalId
  if (row.pending || !s.id || !approval_id) return
  row.pending = true
  paint()
  try { await request(path(s) + '/confirm', { approval_id, tool_call_id: row.id, decision }) }
  catch (e) {
    if (row.approvalId !== approval_id) return
    row.pending = false
    if (s === current) { toast(e.message); schedule() }
  }
}

async function stop(s) {
  s.stopping = true
  paint()
  try { await request(path(s) + '/abort', { turn: s.chat.run?.turn }) }
  catch (e) { s.stopping = false; toast(e.message); schedule() }
}

// A session can keep running while another tab in the sidebar is selected.
// Reconnect by reading state, never by resending a prompt or an approval.
async function run(s, message, action, extension, resolutions) {
  pending.set(s.id, s)
  s.busy = true
  const { turn, step, attempt } = s.chat.run || {}
  if (message) {
    s.chat.add('user', { text: message, time: Date.now() })
    s.chat.optimistic = true
  }
  s.chat.ended = false
  s.chat.error = ''
  toggleTrace(false)
  paint()
  refresh()
  try {
    const body = message
      ? await request(path(s) + '/prompt', { message, budget: absoluteBudget(s.budget) }, crypto.randomUUID())
      : await request(path(s) + '/resume', {
          turn, step, attempt, action,
          extendBudget: absoluteBudget(extension),
          ...(resolutions?.length && { resolutions }),
        })
    if (message) s.budget = undefined
    await readEvents(body, (event, data) => receive(s, event, data))
    if (!s.chat.ended) throw Error(s.chat.error || '连接中断，正在同步会话')
    if (current === s && (!message || ['failed', 'interrupted', 'aborted', 'paused'].includes(s.chat.run?.status))) await sync(s)
  } catch (e) {
    if (current === s) {
      toast(e.message)
      await sync(s)
      if (message && !input.value && !s.busy && s.chat.run?.turn === turn) {
        input.value = message
        input.oninput()
      }
    }
  } finally {
    pending.delete(s.id)
    s.busy = !s.chat.ended && !s.unavailable
    s.stopping = false
    if (current === s) {
      paint()
      if (trace) updateTrace()
    }
    refresh()
  }
}

async function enqueue(kind) {
  const s = current
  const turn = s.chat.run?.turn
  const message = input.value.trim()
  const correcting = !s.busy && kind === 'steer' && s.chat.run?.endReason === 'loop_guard'
  if (!message || !turn || s.sending || (!s.busy && !correcting) || s.demo || s.stopping) return
  const last = s.submission
  const key = last?.turn === turn && last.kind === kind && last.message === message ? last.key : crypto.randomUUID()
  s.submission = { key, turn, kind, message }
  s.sending = true
  controls()
  try {
    const submit = () => request(path(s) + '/' + kind, { message, turn }, key)
    // A lost acknowledgement is safe to retry with the same receipt key.
    const receipt = await submit().catch(err => {
      if (err instanceof TypeError) return submit()
      throw err
    })
    s.submission = null
    s.chat.queued(receipt, message)
    if (s === current && input.value.trim() === message) {
      input.value = ''
      input.oninput()
    } else if (drafts.get(s.id)?.trim() === message) drafts.delete(s.id)
    return true
  } catch (err) {
    if (s === current) toast(err.message)
  } finally {
    s.sending = false
    if (s === current) paint()
  }
}
$('#interrupt').onclick = () => enqueue('interrupt')
$('#steer').onclick = () => enqueue('steer')
$('#followUp').onclick = () => enqueue('follow-up')

const limits = [
  ['maxSteps', '步骤数', 'max_steps'],
  ['maxModelCalls', '模型请求次数', 'max_model_calls'],
  ['maxToolCalls', '工具启动次数', 'max_tool_calls'],
  ['maxChildModelCalls', '每个子任务请求数', 'child_limit'],
  ['toolTimeoutMs', '单工具超时（毫秒）', 'tool_timeout'],
  ['deadlineMs', '时限（分钟）', 'deadline'],
]
function pauseLabel(run) {
  const { reason, detail } = run.pause || {}
  if (reason === 'loop_guard') return guardLabel(detail) + '。已暂停，可输入新指令后继续。'
  if (reason === 'user' && run.stopReason === 'error') return '已安全暂停。模型请求中断，继续时将用相同输入重新生成。'
  if (reason === 'user') return '已安全暂停。已完成的调用会保留，未启动的调用将在恢复后继续。'
  if (reason === 'request_error') return '模型请求失败，扩展已暂停任务。' + detail
  if (reason === 'pre_step') return '扩展在步骤开始前暂停了任务。' + detail
  const limit = limits.find(([, , code]) => code === reason)
  return (reason === 'deadline' ? '已到截止时间' : (limit?.[1] || '运行预算') + '已达上限') + '。' + usageLabel(run)
}

// A draft belongs to the next prompt only. Extensions use higher totals,
// so resending the same cursor can never add the allowance twice.
function budgetForm(s, extend = false) {
  const cursor = s.chat.run
  const form = el('form', 'limits')
  form.append(el('p', '', extend ? '填写新的总上限，留空保留原值。时限从现在起计算。'
    : '仅用于下一轮。留空表示不限，时限包含审批、暂停和离线时间。'))
  for (const [key, label, reason] of limits) {
    const old = cursor?.budget?.[key]
    if (extend && old == null) continue
    const time = key === 'deadlineMs'
    const row = el('label', '', label)
    const field = el('input')
    field.name = key
    field.type = 'number'
    field.min = time ? 1 : extend ? old + 1 : key === 'toolTimeoutMs' ? 1 : 0
    field.max = time ? Math.floor((Number.MAX_SAFE_INTEGER - Date.now()) / 60000) : Number.MAX_SAFE_INTEGER
    field.required = extend && cursor.pause.reason === reason
    field.placeholder = extend ? time ? '原截止时间 ' + new Date(old).toLocaleTimeString() : '当前上限 ' + old : '不限'
    if (!extend) field.value = s.budget?.[key] ?? ''
    row.append(field)
    form.append(row)
  }
  form.append(el('button', '', extend ? '调整并继续' : '保存预算'))
  form.onsubmit = e => {
    e.preventDefault()
    if (current !== s || s.busy || cursor !== s.chat.run) return dialog.close()
    const budget = {}
    for (const [key, value] of new FormData(form)) if (value) budget[key] = Number(value)
    if (extend && budget.deadlineMs && Date.now() + budget.deadlineMs * 60000 <= cursor.budget.deadlineMs) {
      return toast('新的截止时间应晚于原截止时间')
    }
    dialog.close()
    if (extend) run(s, null, undefined, budget)
    else {
      s.budget = Object.keys(budget).length ? budget : undefined
      controls()
    }
  }
  modal(extend ? '追加运行预算' : '下一轮运行预算', form)
}
function absoluteBudget(draft) {
  if (!draft?.deadlineMs) return draft
  return { ...draft, deadlineMs: Date.now() + draft.deadlineMs * 60000 }
}
$('#budget').onclick = () => budgetForm(current)
$('#pause').onclick = async () => {
  const s = current
  const { turn } = s.chat.run
  s.pausing = true
  controls()
  try {
    const cursor = await request(path(s) + '/pause', { turn })
    if (cursor.pauseRequested) receive(s, 'pause_requested', cursor)
  } catch (e) {
    if (s === current) toast(e.message)
  } finally {
    s.pausing = false
    if (s === current) controls()
  }
}

$('#resume').onclick = async () => {
  const s = current
  const cursor = s.chat.run
  if (s.busy || s.sending || !canResume(cursor)) return
  if (cursor.endReason === 'loop_guard' && input.value.trim()) {
    if (!await enqueue('steer') || s !== current || s.chat.run !== cursor) return
  }
  if (cursor.endReason === 'budget_exhausted') return budgetForm(current, true)
  run(current, null, cursor.status === 'incomplete' ? 'continue' : undefined)
}
function reconcileForm(s) {
  const cursor = s.chat.run
  const ids = cursor?.needsReview || []
  if (!ids.length) return
  const form = el('form', 'reconcileForm')
  form.append(el('p', '', '以下工具调用发生异常且无法自动判断是否写入外部系统，请逐项核实后提交恢复：'))
  const controlsById = new Map()
  for (const id of ids) {
    const call = s.chat.calls.get(id)
    const card = el('div', 'reconcileItem')
    card.append(el('strong', '', `${call?.name || '工具'} · ${id}`))
    const select = el('select')
    for (const [val, label] of [
      ['completed', '外部已完成（补录结果）'],
      ['failed', '外部已失败（补录错误）'],
      ['not_executed', '确认未执行（允许重新执行）'],
    ]) {
      const opt = el('option', '', label)
      opt.value = val
      select.append(opt)
    }
    const resultInput = el('input')
    resultInput.placeholder = '填写已核实的外部结果或失败说明'
    const syncField = () => {
      const none = select.value === 'not_executed'
      resultInput.disabled = none
      resultInput.required = !none
      if (none) resultInput.value = ''
    }
    select.onchange = syncField
    syncField()
    controlsById.set(id, { select, resultInput })
    card.append(select, resultInput)
    form.append(card)
  }
  form.append(el('button', '', '提交核实并继续'))
  form.onsubmit = e => {
    e.preventDefault()
    if (current !== s || s.busy || cursor !== s.chat.run) return dialog.close()
    try {
      const choices = Object.fromEntries(
        ids.map(id => {
          const { select, resultInput } = controlsById.get(id)
          return [id, { outcome: select.value, result: resultInput.value }]
        }),
      )
      const resolutions = buildResolutions(ids, choices)
      dialog.close()
      run(s, null, undefined, undefined, resolutions)
    } catch (err) { toast(err.message) }
  }
  modal('核实工具副作用', form)
}
$('#reconcile').onclick = () => reconcileForm(current)
$('#regenerate').onclick = () => {
  if (!current.busy && current.chat.run?.status === 'incomplete' && canResume(current.chat.run)) {
    run(current, null, 'regenerate')
  }
}
$('#composer').onsubmit = async e => {
  e.preventDefault()
  if (send.disabled) return
  let s = current
  if (s.busy && !s.demo) return stop(s)
  if (s.chat.run?.endReason === 'loop_guard') return $('#resume').click()
  const message = input.value.trim()
  if (!message) return
  if (!s.id) {
    creating = true
    input.readOnly = true
    controls()
    try {
      const name = [...message.split('\n')[0]].slice(0, 32).join('')
      const confirm = confirmation()
      const data = await request('/sessions', { name, thinkingLevel: level, confirm_tools: confirm })
      if (current !== s) return refresh()
      s = { ...newChat(), budget: s.budget, id: data.id, title: name, model: data.model, level: data.thinkingLevel, confirm }
      select(s)
    } catch (e) { toast(e.message); return }
    finally { creating = false; input.readOnly = false; controls() }
  }
  input.value = ''
  input.oninput()
  run(s, message)
}

async function init() {
  select(newChat())
  try {
    const server = await Promise.all([request('/health'), request('/tools')])
    health = server[0]
    tools = server[1]
    level = health.thinking_level
    $('#count').textContent = tools.length
    $('#server').textContent = '已连接 · pi-server'
    $('.connection').classList.add('online')
    controls()
    await refresh()
  } catch { $('#server').textContent = '服务连接失败' }
}
const route = location.hash
await init()
if (route === '#demo') play()
else if (route.startsWith('#session/')) openSession(decodeURIComponent(route.slice(9)))
