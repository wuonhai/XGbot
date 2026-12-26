import { Conversation, canReconcile, canResume, readEvents, userText, active } from './events.mjs'
import { $, el, button, icon, dissolve, erase, keyedList, motionAllowed, reveal, setText, toggleDrawer } from './dom.mjs'
import { mountWorkspace } from './workspace.mjs'
import { TaskFeed, taskLabels } from './timeline.mjs'
import { toast, dismissToast, formatError, transcript, showRecovery, usageLabel, guardLabel, buildWaveDots } from './view.mjs'
import { createHitlDock, openReconcileModal } from './hitl.mjs'
import { createSettingsModal, normalizePermMode } from './settings.mjs'
import { createUIStateStore } from './ui/state.mjs'
import { warmupOpenBlocksPool } from './ui/openblocks_pool.mjs'
import * as openblocks from './vendor/openblocks/web.mjs'

const input = $('#prompt'), send = $('#send'), scroll = $('#scroll'), dialog = $('dialog')
const shell = $('#composerShell'), island = $('#islandState'), portrait = $('#portrait')
const statusEl = $('#status'), statusDetail = el('span')
statusEl.append(buildWaveDots(), statusDetail)
const states = {
  idle: '', asking: '等待回复', checking: '等待确认', paused: '正在暂停',
  writing: '正在回答', working: '正在处理', thinking: '正在思考',
}

let advancedUiPref = (() => {
  try { return localStorage.getItem('xgbot.advancedUi') !== 'false' }
  catch { return true }
})()
let permissionMode = (() => {
  try { return normalizePermMode(localStorage.getItem('xgbot.permissionMode') || 'default') }
  catch { return 'default' }
})()

const smallScreen = matchMedia('(max-width: 760px)')
const pending = new Map()
const feed = new TaskFeed()
const drafts = new Map()
let board, topicIndex = { topics: [], pending: 0 }, selectedTopic, draftKey, refreshSeq = 0
let sessions = [], health = {}
let current, pinned = true, creating = false
let frame, activePopover = null
let attachments = []

const mainChat = () => !!board && current?.id === board.chatSessionId
const focusedTask = () => board?.tasks.find(t => t.sessionId === current?.id)
const path = s => '/sessions/' + encodeURIComponent(s.id)
const newChat = () => ({ chat: new Conversation(), title: '新会话' })
const nameOf = s => s.name || userText(s.firstMessage || '').slice(0, 38) || '未命名会话'
const blocked = ({ run, inbox }) => ['failed', 'interrupted', 'incomplete', 'paused'].includes(run?.status)
  || !!run?.needsReview?.length || (run?.status === 'aborted' && inbox.length > 0)

async function request(url, body, key, method, keepalive = false) {
  const init = method || body !== undefined ? {
    method: method || 'POST',
    keepalive,
    ...(body !== undefined && { body: JSON.stringify(body) }),
    headers: {
      ...(body !== undefined && { 'Content-Type': 'application/json' }),
      ...(key && { 'Idempotency-Key': key }),
    },
  } : {}
  let response
  try { response = await fetch(url, init) }
  catch (err) { workspace.connection(false); throw err }
  workspace.connection(true)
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
  if (node.ariaLabel && !node.title) node.title = node.ariaLabel
}

function modal(name, ...nodes) {
  closePopovers()
  dialog.classList.remove('settingsModal')
  $('#settingsBack').hidden = true
  $('dialog h2').textContent = name
  $('#dialogBody').replaceChildren(...nodes)
  dialog.showModal()
}
$('#closeDialog').onclick = () => dialog.close()
dialog.onclose = () => {
  if (!dialog.open) {
    if (dialog.contains($('#toast'))) dismissToast()
    dialog.classList.remove('settingsModal')
    $('#settingsBack').hidden = true
    $('#dialogBody').replaceChildren()
  }
}
dialog.onclick = e => {
  if (e.target !== dialog) return
  const r = dialog.getBoundingClientRect()
  if (e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom) dialog.close()
}

function closePopovers() {
  if (!activePopover) return
  const { panel, trigger } = activePopover
  activePopover = null
  trigger?.setAttribute('aria-expanded', 'false')
  if (panel.contains(document.activeElement)) trigger.focus({ preventScroll: true })
  panel.inert = true
  panel.dataset.state = 'exiting'
  const finish = () => {
    if (panel.dataset.state !== 'exiting') return
    panel.hidden = true
    delete panel.dataset.state
  }
  if (motionAllowed()) Promise.allSettled(panel.getAnimations().map(a => a.finished)).then(finish)
  else finish()
}

function togglePopover(panel, trigger) {
  dismissToast()
  if (activePopover?.panel === panel) {
    closePopovers()
    return false
  }
  closePopovers()
  panel.dataset.placement = 'bottom'
  panel.inert = false
  panel.hidden = false
  panel.dataset.state = 'entering'
  trigger?.setAttribute('aria-expanded', 'true')
  activePopover = { panel, trigger }
  requestAnimationFrame(() => {
    if (activePopover?.panel === panel) panel.dataset.state = 'open'
  })
  return true
}

document.addEventListener('pointerdown', e => {
  if (!activePopover) return
  const { panel, trigger } = activePopover
  if (panel.contains(e.target) || trigger?.contains(e.target)) return
  closePopovers()
})

function uiStoreFor(session) {
  if (!session.enableUi) return null
  const id = session.id
  const url = path(session) + '/ui-state'
  return createUIStateStore(session.uiState,
    patch => request(url, patch, undefined, 'PUT', true),
    err => {
      if (current?.id === id) toast(err.status === 409
        ? '其他页面已更改此项，请刷新后重新调整'
        : '交互状态保存失败，' + err.message)
    }, id)
}

window.addEventListener('pagehide', () => current?.uiStore?.flush())
window.addEventListener('online', () => current?.uiStore?.flush())

function fillDraftFromUi(text, mode) {
  const original = input.value, session = current
  const start = input.selectionStart, end = input.selectionEnd
  if (!original.trim()) input.value = text
  else if (input.value !== text && !input.value.endsWith('\n' + text)) {
    input.setRangeText('\n' + text, input.value.length, input.value.length, 'end')
  }
  input.oninput()
  input.focus()
  const filled = input.value
  if (filled === original) return
  toast(mode === 'queue' && current?.busy
    ? '已填入补充指令草稿，按 Enter 自动排队'
    : '已填入指令草稿，确认后按 Enter 发送', () => {
    if (current !== session || input.value !== filled) return toast('草稿已有更改，已保留最新内容')
    input.value = original
    input.oninput()
    input.focus()
    input.setSelectionRange(start, end)
  })
}

function askFromUi(text) {
  const clean = String(text ?? '').trim()
  if (!clean) return
  const isBlocked = current && !current.busy && blocked(current.chat)
  if (!current || current.busy || current.loading || current.unavailable || creating || isBlocked) {
    return fillDraftFromUi(clean)
  }
  input.value = clean
  input.oninput()
  $('#composer').requestSubmit()
}

const render = transcript($('#messages'), scroll, {
  openblocks,
  onDraft: fillDraftFromUi,
  onAsk: askFromUi,
  onDocument: (title, text) => workspace.preview(title, text),
  openTask: id => openSession(id),
  isAdvancedUiEnabled: () => advancedUiPref,
})

const hitl = createHitlDock({
  decide,
  updateSend,
  onReconcile: s => openReconcileModal(s, {
    modal,
    dialog,
    getCurrent: () => current,
    onSubmit: (sess, resolutions) => run(sess, null, undefined, resolutions),
  }),
})

async function setPermissionMode(nextId) {
  let canonical = normalizePermMode(nextId)
  const s = current
  if (s?.id) {
    const res = await request(path(s) + '/permission-mode', { permissionMode: canonical }, undefined, 'PUT')
    canonical = normalizePermMode(res.permissionMode || canonical)
    s.permissionMode = canonical
  }
  permissionMode = canonical
  try { localStorage.setItem('xgbot.permissionMode', canonical) } catch { /* ignore */ }
  controls()
  return canonical
}

function focusHistory() {
  const target = matchMedia('(pointer: coarse)').matches ? $('#sidebar .fold') : $('#historySearch')
  target.focus({ preventScroll: true })
}

function sidebar(open) {
  if (open && smallScreen.matches) workspace.profile(false)
  toggleDrawer('drawer', open)
  if (!open && $('#sidebar').contains(document.activeElement)) $('#chatToggle').focus({ preventScroll: true })
  $('#sidebar').inert = !open
  $('#chatToggle').setAttribute('aria-expanded', String(open))
  if (open) {
    dismissToast()
    sessionList()
    focusHistory()
  }
}

const workspace = mountWorkspace({
  modal,
  closePopovers,
  sidebar,
  sessionBucket,
  openSession,
  request,
  refresh,
  openTopic: topic => {
    if (pending.has(board.chatSessionId)) return toast('主聊天正在运行，完成后再切换主题')
    selectedTopic = topic
    start()
  },
  state: () => ({
    current,
    board,
    topicIndex,
    pending,
    cards: feed.cards,
  }),
})

const openSettings = createSettingsModal({
  dialog,
  request,
  workspace,
  getState: () => ({
    current,
    health,
    permissionMode,
    advancedUiPref,
  }),
  onPermissionChange: setPermissionMode,
  onChartsChange: enabled => {
    advancedUiPref = enabled
    try { localStorage.setItem('xgbot.advancedUi', String(enabled)) }
    catch { toast('这个选择只在本次打开的页面生效') }
    paint()
  },
})

$('#shade').onclick = () => { sidebar(false); workspace.profile(false) }
$('#sidebar .fold').onclick = () => sidebar(false)
$('#chatToggle').onclick = () => sidebar($('#sidebar').inert)
$('#historySearch').oninput = sessionList
$('#historySearch').onkeydown = e => {
  if (e.key === 'Enter' && !e.isComposing) $('#sessions .session')?.click()
}
smallScreen.onchange = () => {
  sidebar(false)
  if (smallScreen.matches && stagedTurn) bottom()
}

document.addEventListener('keydown', e => {
  if (e.key === 'Escape') {
    if (activePopover) {
      const { trigger } = activePopover
      closePopovers()
      trigger.focus()
      return
    }
    if (dialog.open) return
    if (!$('#sidebar').inert && !$('#profile').contains(document.activeElement)) sidebar(false)
    else workspace.profile(false)
  }
  if ((e.ctrlKey || e.metaKey) && !dialog.open && e.key === ',') {
    e.preventDefault()
    closePopovers()
    openSettings('general')
  }
  if ((e.ctrlKey || e.metaKey) && !e.shiftKey && e.key.toLowerCase() === 'k' && !dialog.open) {
    e.preventDefault()
    closePopovers()
    sidebar(true)
    $('#historySearch').focus()
    $('#historySearch').select()
  }
  if ((e.ctrlKey || e.metaKey) && e.shiftKey && e.key.toLowerCase() === 's' && !dialog.open) {
    e.preventDefault()
    closePopovers()
    sidebar($('#sidebar').inert)
  }
})

function confirmDeleteSession(item, row) {
  const name = nameOf(item)
  const box = el('div', 'confirmDelete')
  box.append(el('p', '', `确定永久删除会话「${name}」及其执行记录？此操作不可撤销。`))
  const actions = el('div', 'actions')
  actions.append(
    button('取消', () => dialog.close()),
    button('删除会话', async e => {
      const confirm = e.currentTarget
      confirm.disabled = true
      confirm.ariaBusy = 'true'
      const remove = row.querySelector('.sessionDel')
      remove.disabled = true
      try {
        await request('/sessions/' + encodeURIComponent(item.id), undefined, undefined, 'DELETE')
        if (box.isConnected) dialog.close()
        sessions = sessions.filter(s => s.id !== item.id)
        drafts.delete(item.id)
        pending.delete(item.id)
        await erase(row)
        if (current?.id === item.id) {
          input.value = ''
          clearAttachments()
          start()
        } else {
          sessionList()
          if (!$('#sidebar').inert && document.activeElement === document.body) focusHistory()
        }
        toast('会话已删除')
        refresh()
      } catch (e) {
        remove.disabled = confirm.disabled = false
        confirm.ariaBusy = 'false'
        toast(e.message)
      }
    }, 'danger'),
  )
  box.append(actions)
  modal('删除会话', box)
}

function sessionBucket(modified) {
  const now = new Date()
  const todayStart = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime()
  const ts = new Date(modified).getTime()
  if (ts >= todayStart) return '今天'
  if (ts >= todayStart - 86400000) return '昨天'
  if (ts >= todayStart - 7 * 86400000) return '7 天内'
  return '更早'
}

const drawSessions = keyedList($('#sessions'))
function sessionList() {
  workspace.update()
  $('#newChat').toggleAttribute('hidden', mainChat())
  if ($('#sidebar').inert) return
  const query = $('#historySearch').value.trim().toLowerCase()
  drawSessions(place => {
    let group = '', found = false
    for (const item of sessions) {
      const name = nameOf(item)
      const preview = query && item.firstMessage !== '(no messages)' ? userText(item.firstMessage || '') : ''
      if (query && !name.toLowerCase().includes(query) && !preview.toLowerCase().includes(query)) continue
      found = true
      if (!query) {
        const bucket = sessionBucket(item.modified)
        if (group !== bucket) {
          group = bucket
          place('day/' + bucket, [], () => el('div', 'sessionGroupLabel', bucket))
        }
      }
      const selected = item.id === current?.id, running = pending.has(item.id)
      const main = item.id === board?.chatSessionId
      const snippet = preview !== name ? preview.slice(0, 120) : ''
      place(item.id, [name, snippet, running, selected, main], () => {
        const b = button('', () => {
          if (smallScreen.matches) sidebar(false)
          openSession(item.id)
        }, 'session')
        b.append(el('span', '', name))
        if (running) b.append(el('small', 'runningTag', '进行中'))
        if (snippet) b.append(el('span', 'snippet', snippet))
        b.classList.toggle('selected', selected)
        b.title = name
        if (main) return b
        const row = el('div', 'sessionRow')
        const del = button('', () => confirmDeleteSession(item, row), 'icon sessionDel', 'trash')
        del.ariaLabel = del.title = '删除会话'
        row.append(b, del)
        return row
      })
    }
    if (!found) place('empty', [!!query], () => {
      const empty = el('div', 'empty', query ? '没有匹配的会话' : '无近期聊天')
      empty.prepend(icon(query ? 'search' : 'chat'))
      return empty
    })
  })
}

let topicSeq = 0
async function refreshTopics() {
  const seq = ++topicSeq
  try {
    const index = await request('/topics')
    if (seq !== topicSeq) return
    topicIndex = index
    if (selectedTopic && !index.topics.some(t => t.id === selectedTopic.id)) {
      selectedTopic = null
      if (mainChat()) select(current)
    }
    workspace.update()
  } catch (e) { toast('主题刷新失败，' + e.message) }
}

async function refresh(withTopics = false) {
  const seq = ++refreshSeq
  const prevChatId = board?.chatSessionId
  try {
    const fetchTimeline = () => request('/timeline', undefined, undefined, board ? 'GET' : 'PUT')
      .catch(e => {
        if (board && e.status === 404) {
          board = null
          selectedTopic = null
          return request('/timeline', undefined, undefined, 'PUT')
        }
        throw e
      })
    const [list, timeline, schedules, bot] = await Promise.all([
      request('/sessions'), fetchTimeline(),
      request('/schedules').catch(e => { toast('定时任务刷新失败，' + e.message); return null }),
      request('/bot').catch(e => { toast('助手资料加载失败，' + e.message); return null }),
    ])
    if (withTopics) await refreshTopics()
    if (seq !== refreshSeq) return
    sessions = list
    board = timeline
    if (prevChatId && prevChatId !== timeline.chatSessionId && current?.id === prevChatId) {
      openSession(timeline.chatSessionId)
    }
    if (bot) workspace.syncBot(bot)
    if (schedules) workspace.syncSchedules(schedules.schedules)
    const summaries = new Map(list.map(s => [s.id, s]))
    for (const task of board.tasks) {
      const sInfo = summaries.get(task.sessionId)
      if (sInfo?.messageCount && sInfo.firstMessage !== '(no messages)') {
        task.preview = userText(sInfo.firstMessage || '').slice(0, 180)
      }
      if (task.status !== 'running' || pending.has(task.sessionId) || current.id === task.sessionId) continue
      const s = { ...newChat(), id: task.sessionId, title: task.title, busy: true, loading: true }
      pending.set(s.id, s)
      sync(s)
    }
    sessionList()
    paint()
  } catch (e) { toast(e.message) }
}
$('#refresh').onclick = () => refresh(true)
document.addEventListener('visibilitychange', () => {
  if (board && !document.hidden) refresh(true)
})

$('#account').onclick = e => {
  if (togglePopover($('#accountMenu'), $('#account'))) {
    $('#exportMenu').hidden = !workspace.canExport()
    if (!e.detail) $('#accountMenu button:not([hidden])').focus()
  }
}
$('#accountMenu').onkeydown = e => {
  if (e.key === 'Tab') return closePopovers()
  if (!['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(e.key)) return
  e.preventDefault()
  const items = [...e.currentTarget.querySelectorAll('button:not([hidden])')]
  const index = items.indexOf(document.activeElement)
  const next = e.key === 'Home' ? 0 : e.key === 'End' ? items.length - 1
    : (index + (e.key === 'ArrowUp' ? -1 : 1) + items.length) % items.length
  items[next].focus()
}
$('#settings').onclick = () => { closePopovers(); openSettings('general') }
$('#menuMemory').onclick = () => { closePopovers(); openSettings('memory') }
for (const btn of document.querySelectorAll('.suggestItem')) {
  btn.onclick = () => {
    const prompt = btn.dataset.prompt
    if (input.value.trim()) return fillDraftFromUi(prompt)
    input.value = prompt
    input.oninput()
    input.focus()
  }
}

function renderAttachments() {
  const bar = $('#attachments')
  if (!bar) return
  bar.replaceChildren()
  bar.hidden = attachments.length === 0
  for (const att of attachments) {
    const chip = el('div', 'attachChip')
    chip.append(icon('file'), el('span', 'attachName', att.name))
    const rm = button('', () => {
      dissolve(rm)
      attachments = attachments.filter(a => a !== att)
      renderAttachments()
      controls()
    }, 'icon attachRemove', 'x')
    rm.type = 'button'
    rm.ariaLabel = '移除附件 ' + att.name
    chip.append(rm)
    bar.append(chip)
  }
}

function clearAttachments() {
  attachments = []
  renderAttachments()
}

function composeOutgoingMessage(rawText) {
  const parts = attachments.map(att => `[附件: ${att.name}]\n\`\`\`\n${att.text}\n\`\`\``)
  if (rawText) parts.push(rawText)
  return parts.join('\n\n')
}

$('#attach').onclick = () => $('#file').click()
$('#file').onchange = async e => {
  const owner = attachments
  const files = [...(e.target.files || [])]
  e.target.value = ''
  if (!files.length) return
  const limit = 6 - owner.length
  if (files.length > limit) toast('每条消息最多添加 6 个文本文件')
  for (const file of files.slice(0, limit)) {
    if (file.type.startsWith('image/')) { toast('目前只能添加文本文件'); continue }
    if (file.size > 200 * 1024) { toast(`文件「${file.name}」超过 200 KB 限制`); continue }
    try {
      const data = await file.arrayBuffer()
      if (owner !== attachments) return
      const text = new TextDecoder('utf-8', { fatal: true }).decode(data)
      if (text.includes('\0')) { toast(`「${file.name}」不是可读文本文件`); continue }
      attachments.push({ name: file.name, text })
    } catch { toast(`无法读取「${file.name}」，请添加 UTF-8 文本文件`) }
  }
  renderAttachments()
  controls()
  input.focus()
}

function setBottomDir(dir) {
  const btn = $('#bottom')
  if (btn.dataset.dir === dir) return
  btn.dataset.dir = dir
  btn.replaceChildren(icon(dir === 'up' ? 'up' : 'down'))
  btn.ariaLabel = btn.title = dir === 'up' ? '回到回答开头' : '回到最新消息'
}

let stagedTurn = null
function clearStage() {
  stagedTurn = null
  const sp = $('#stageSpacer')
  if (sp) sp.style.height = '0px'
}
function updateStageSpacer() {
  const sp = $('#stageSpacer')
  if (!sp) return
  if (!stagedTurn?.userEl?.isConnected) {
    stagedTurn = null
    sp.style.height = '0px'
    return
  }
  const visualTop = Math.round(Math.min(132, Math.max(88, scroll.clientHeight * 0.14)))
  const msgEl = $('#messages')
  const turnEnd = msgEl.offsetTop + msgEl.offsetHeight
  const turnHeight = Math.max(0, turnEnd - stagedTurn.userEl.offsetTop)
  const needed = Math.max(0, (scroll.clientHeight - visualTop - 40) - turnHeight)
  sp.style.height = needed + 'px'
}
function stageLatestTurn() {
  if (smallScreen.matches) return bottom()
  const users = $('#messages')?.querySelectorAll(':scope > article.user')
  const userEl = users?.length ? users[users.length - 1] : null
  if (!userEl) return bottom()
  stagedTurn = { userEl }
  pinned = false
  updateStageSpacer()
  const visualTop = Math.round(Math.min(132, Math.max(88, scroll.clientHeight * 0.14)))
  const targetTop = Math.max(0, userEl.offsetTop - visualTop)
  const smooth = !matchMedia('(prefers-reduced-motion: reduce)').matches
  scroll.scrollTo({ top: targetTop, behavior: smooth ? 'smooth' : 'auto' })
  requestAnimationFrame(syncScrollNav)
}

function syncScrollNav() {
  const sp = $('#stageSpacer')
  const stagePad = sp ? sp.offsetHeight : 0
  const effectiveScrollHeight = scroll.scrollHeight - stagePad
  const atBottom = render.atEnd && effectiveScrollHeight - scroll.scrollTop - scroll.clientHeight < 48
  if (!stagedTurn) pinned = atBottom
  else if (atBottom && stagePad === 0 && scroll.scrollTop > 0) pinned = true
  else pinned = false
  const btn = $('#bottom')
  if (!atBottom) {
    setBottomDir('down')
    btn.toggleAttribute('hidden', false)
  } else {
    const lastAns = render.lastAnswerNode()
    const scrollRect = scroll.getBoundingClientRect()
    const ansRect = lastAns ? lastAns.getBoundingClientRect() : null
    const topOffscreen = Boolean(ansRect && ansRect.top < scrollRect.top + 72 && effectiveScrollHeight > scroll.clientHeight + 80)
    if (topOffscreen) setBottomDir('up')
    btn.toggleAttribute('hidden', !topOffscreen)
  }
}

function bottom() {
  clearStage()
  pinned = true
  if (!render.atEnd) render.sync(current, true)
  scroll.scrollTop = scroll.scrollHeight
  syncScrollNav()
}
$('#bottom').onclick = () => {
  if ($('#bottom').dataset.dir === 'up') {
    const lastAns = render.lastAnswerNode()
    if (lastAns) {
      clearStage()
      pinned = false
      const smooth = !matchMedia('(prefers-reduced-motion: reduce)').matches
      lastAns.scrollIntoView({ behavior: smooth ? 'smooth' : 'auto', block: 'start' })
      requestAnimationFrame(syncScrollNav)
      return
    }
  }
  const smooth = !matchMedia('(prefers-reduced-motion: reduce)').matches
  clearStage()
  pinned = true
  if (!render.atEnd) render.sync(current, true)
  scroll.scrollTo({ top: scroll.scrollHeight, behavior: smooth ? 'smooth' : 'auto' })
  requestAnimationFrame(syncScrollNav)
}
$('#messages').onclick = e => {
  if (e.target.closest('.line[aria-expanded=true], .activity-head[aria-expanded=true], summary')) {
    requestAnimationFrame(syncScrollNav)
  }
  // Reveal the existing copy action at the tap, even within a screenful of text.
  if (!smallScreen.matches || !getSelection()?.isCollapsed ||
      e.target.closest('a,button,summary,input,textarea,select,label,pre,.xg-ob-root')) return
  const wrap = e.target.closest('.messageWrap')
  const copy = wrap?.closest('article')?.querySelector('.meta button')
  if (!copy) return
  const y = Math.max(scroll.getBoundingClientRect().top + 6, e.clientY - 56)
  copy.parentElement.style.top = y - wrap.getBoundingClientRect().top + 'px'
  copy.focus({ preventScroll: true })
}
scroll.onscroll = () => {
  render.onScroll()
  syncScrollNav()
}
const pinObserver = new ResizeObserver(() => {
  if (stagedTurn) {
    updateStageSpacer()
    if (pinned) {
      clearStage()
      scroll.scrollTop = scroll.scrollHeight
    }
    syncScrollNav()
  } else if (pinned) {
    bottom()
  } else {
    syncScrollNav()
  }
})
pinObserver.observe($('#chat'))
pinObserver.observe(scroll)

function updateSend() {
  const { busy, sending } = current
  const answer = hitl.reply?.field
  const hasPayload = answer ? !!answer.value.trim() : !!(input.value.trim() || attachments.length)
  const showStop = busy && !hasPayload
  const action = showStop ? 'stop' : 'up'
  if (!send.firstChild.classList.contains(action)) send.replaceChildren(icon(action))
  const label = showStop ? '停止生成' : answer ? '发送回答' : busy ? '补充指令' : '发送消息'
  if (send.title !== label) send.ariaLabel = send.title = label
  const disabled = input.disabled || !!answer?.disabled || (!showStop && (sending || !hasPayload))
  if (send.disabled !== disabled) send.disabled = disabled
}

const pendingApprovals = chat => chat.rows.filter(r => r.kind === 'tool' && r.state === 'approval')

function controls(approvals = pendingApprovals(current.chat)) {
  const { busy, loading, chat, stopping } = current
  const correcting = !busy && chat.run?.endReason === 'loop_guard' && canResume(chat.run)
  const isBlocked = !busy && blocked(chat) && !correcting
  input.toggleAttribute('disabled', !!(loading || current.unavailable || creating || stopping || isBlocked))
  $('#attach').toggleAttribute('disabled', input.disabled)
  updateSend()
  $('#resume').toggleAttribute('disabled', !!current.sending)
  const placeholder = correcting ? '输入新指令，回车继续当前任务'
    : isBlocked ? (chat.run?.needsReview?.length ? '核实后可以继续聊天'
      : chat.run?.status === 'incomplete' ? '回答已截断，请点击上方「继续生成」或「重新生成这一步」'
      : '当前任务已中断，请点击上方按钮继续')
    : busy ? '补充指令，回车自动排队…' : '想聊点什么？'
  if (input.placeholder !== placeholder) input.placeholder = placeholder
  shell.classList.toggle('is-streaming', Boolean(busy && !approvals.length && !stopping && !chat.run?.retry))
  workspace.update()
}

const autoSize = CSS.supports('field-sizing', 'content')
input.oninput = () => {
  if (current.enableUi && !current.busy && input.value) warmupOpenBlocksPool()
  if (!autoSize) {
    input.style.height = 'auto'
    if (input.value) input.style.height = input.scrollHeight + 'px'
  }
  updateSend()
}
$('#composer').onkeydown = e => {
  if (e.target.tagName !== 'TEXTAREA') return
  if (e.key === 'Enter' && !e.shiftKey && !e.isComposing && e.keyCode !== 229) {
    e.preventDefault()
    if (hitl.reply && !e.target.value.trim()) return
    $('#composer').requestSubmit()
  }
}

function taskContext(task) {
  const topic = mainChat() && selectedTopic
  $('#new').toggleAttribute('hidden', mainChat())
  $('#scopeBar').toggleAttribute('hidden', !task && !topic)
  if (task || topic) {
    setText($('#scopeKind'), task ? '任务' : '主题')
    setText($('#scopeName'), task?.title || topic?.title || '')
    $('#showBrief').toggleAttribute('hidden', !task?.topicId)
    $('#clearScope').toggleAttribute('disabled', !!(topic && current.busy))
  }
  const siblings = [...feed.cards.values()].filter(c => (c.live || c.status === 'review') && c.id !== task?.id)
  const strip = $('#parallel')
  strip.toggleAttribute('hidden', !siblings.length || (!task && !mainChat()))
  const sig = siblings.map(c => [c.id, c.status, c.step, c.title].join(':')).join('|')
  if (sig !== strip.dataset.sig) {
    strip.dataset.sig = sig
    strip.replaceChildren(...siblings.map(c => {
      const b = button('', () => openSession(c.sessionId), 'taskChip')
      b.append(el('span', '', c.title), el('small', '', taskLabels[c.status] + (c.step ? ' · 第 ' + c.step + ' 步' : '')))
      return b
    }))
  }
}
$('#clearScope').onclick = () => { if (mainChat()) selectedTopic = null; start() }
$('#showBrief').onclick = () => workspace.showBrief(focusedTask())

function pauseLabel(run) {
  const { reason, detail } = run.pause || {}
  if (reason === 'loop_guard') return guardLabel(detail) + '。已暂停，可输入新指令后继续。'
  if (reason === 'user' && run.stopReason === 'error') return '已安全暂停。模型请求中断，继续时将用相同输入重新生成。'
  if (reason === 'user') return '已安全暂停。已完成的调用会保留，未启动的调用将在恢复后继续。'
  if (reason === 'request_error') return '模型请求失败，已暂停任务。' + detail
  return '运行已暂停。' + (run.usage ? usageLabel(run) : '')
}

function paint() {
  const { chat, busy, loading, stopping } = current
  const { rows, run } = chat
  const merged = feed.merge(mainChat() ? rows : [], board?.tasks || [], pending)
  const visible = mainChat() ? merged : rows
  render.sync(current, pinned, visible)
  const task = focusedTask()
  taskContext(task)
  showRecovery(chat)
  const approvals = pendingApprovals(chat)
  hitl.render(current, approvals)
  const blank = !busy && !loading && !visible.length && !chat.error && !run
  const isEmpty = blank && !task
  $('#taskStart').toggleAttribute('hidden', !blank || !task)
  if (blank && task) setText($('#taskStart h2'), task.title)
  $('main')?.classList.toggle('is-empty', isEmpty)
  $('#welcome').toggleAttribute('hidden', !isEmpty)
  const live = busy && chat.blocks.find(r => r.live)
  const running = busy && !live && Array.from(chat.calls.values()).some(r => active(r.state))
  const waiting = !approvals.length && (loading || stopping || run?.pauseRequested || run?.retry || (busy && !live && !running))
  const mood = stopping ? 'paused' : !busy ? 'idle'
    : approvals.length ? (approvals[0].name === 'ask_user' ? 'asking' : 'checking')
    : run?.retry || run?.pauseRequested ? 'paused'
    : live?.kind === 'text' ? 'writing' : running ? 'working' : 'thinking'
  if (portrait.dataset.mood !== mood) portrait.dataset.mood = mood
  setText(island, stopping ? '正在停止' : run?.retry && busy ? '等待重试' : states[mood])
  statusEl.toggleAttribute('hidden', !waiting)
  if (waiting) {
    const retry = run?.retry
    setText(statusDetail, loading ? '正在载入聊天'
      : run?.pauseRequested ? '正在等待已启动的操作完成'
      : retry ? `请求失败${retry.status ? ` (HTTP ${retry.status})` : ''}，等待第 ${retry.attempt} 次重试` : '')
  }
  showNotice(chat, busy)
  controls(approvals)
  syncScrollNav()
}

function showNotice(chat, busy) {
  const { run } = chat
  const hide = !!busy || canReconcile(run) || (!chat.error && !blocked(chat) && !canResume(run))
  $('#notice').toggleAttribute('hidden', hide)
  if (hide) return
  const review = run?.needsReview?.length
  const truncated = run?.status === 'incomplete'
  const partial = run?.status === 'failed' && run.stopReason === 'error'
    && chat.outputs.some(o => o.turn === run.turn && o.step === run.step && o.attempt === run.attempt && o.status === 'failed')
  const reason = review ? '上次操作的结果还不确定，请先核实。'
    : truncated ? '回答已达到输出上限。可以接着写，或用相同输入重新生成这一步。'
    : run?.status === 'paused' ? pauseLabel(run)
    : run?.status === 'aborted' ? '已停止生成' : '任务中断'
  const cleanError = formatError(chat.error)
  setText($('#notice div'), review ? reason : partial
    ? '中断前的回答已单独保留。继续时会使用原输入重新生成这一步。' + (cleanError ? ' ' + cleanError : '')
    : (cleanError || reason))
  $('#resume').toggleAttribute('hidden', !canResume(run))
  setText($('#resume').lastChild, truncated ? '继续生成' : partial ? '重新生成这一步' : '从断点继续')
  $('#regenerate').toggleAttribute('hidden', !truncated || !canResume(run))
}

function schedule() {
  if (!frame) frame = requestAnimationFrame(() => { frame = 0; paint() })
}

function draftFor(id) {
  return id && id === board?.chatSessionId && selectedTopic ? id + '/' + selectedTopic.id : id ?? null
}

function select(s) {
  dismissToast()
  // Text and files share one owner, including when a topic uses the main session.
  if (current && (current.id || (!creating && s.id)) && (input.value || attachments.length)) {
    drafts.set(draftKey, { text: input.value, attachments })
  }
  closePopovers()
  if (dialog.open) dialog.close()
  if (smallScreen.matches) sidebar(false)
  if (current !== s) current?.uiStore?.flush()
  current = s
  $('h1').textContent = s.title
  document.title = s.title + ' · ' + ($('#portraitName')?.textContent || 'XGbot')
  draftKey = draftFor(s.id)
  const draft = drafts.get(draftKey)
  drafts.delete(draftKey)
  input.value = draft?.text || ''
  attachments = draft?.attachments || []
  renderAttachments()
  input.oninput()
  sessionList()
  paint()
  bottom()
  history.replaceState(null, '', s.id ? '#session/' + encodeURIComponent(s.id) : location.pathname)
}

async function sync(s) {
  clearTimeout(s.poll)
  try {
    const data = await request(path(s))
    if (s !== current && pending.get(s.id) !== s) return
    s.chat = Conversation.restore(data, s.chat)
    s.enableUi = Boolean(data.enableUi)
    s.uiStore ??= uiStoreFor(data)
    s.permissionMode = data.permissionMode || ''
    s.busy = !s.chat.ended
    s.unavailable = false
    s.loading = false
    s.stopping = false
    if (s.busy) {
      pending.set(s.id, s)
      s.poll = setTimeout(() => sync(s), 1200)
    } else if (pending.get(s.id) === s) {
      feed.finish(s)
      pending.delete(s.id)
      refresh(s.id === board?.chatSessionId)
    }
    paint()
  } catch (e) {
    if (s !== current && pending.get(s.id) !== s) return
    pending.delete(s.id)
    s.busy = false
    s.loading = false
    s.chat.error = '会话同步失败，请重新打开会话。' + e.message
    s.unavailable = true
    paint()
  }
}

function openSession(id) {
  if (id === current?.id && !current.unavailable) {
    if (draftKey !== draftFor(id)) return select(current)
    if (dialog.open) dialog.close()
    paint()
    return
  }
  if (pending.has(id)) return select(pending.get(id))
  const item = sessions.find(s => s.id === id)
  const task = board?.tasks.find(t => t.sessionId === id)
  const s = { ...newChat(), id, title: task?.title || (item ? nameOf(item) : '聊天'), loading: true }
  select(s)
  sync(s)
}

function start() {
  sidebar(false)
  if (board) openSession(board.chatSessionId)
  else select(newChat())
  input.focus()
}
$('#newChat').onclick = $('#new').onclick = start

function receive(s, type, data) {
  if (type === 'background_notices') {
    const items = Array.isArray(data?.notices) ? data.notices : []
    if (items.length) {
      const summary = items.length === 1
        ? `${items[0].title || '后台任务'}：${items[0].summary || '已更新'}`
        : `收到 ${items.length} 条后台任务更新`
      toast(summary)
      refresh(false)
    }
    return
  }
  s.chat.event(type, data)
  if (s !== current) {
    if (pending.get(s.id) === s) schedule()
    return
  }
  if (type === 'approval_required') {
    pinned = true
    requestAnimationFrame(bottom)
  }
  schedule()
}

async function decide(row, decision, opts = null) {
  const s = current
  const approval_id = row.approvalId
  if (row.pending || !s.id || !approval_id) return
  row.pending = true
  paint()
  const payload = { approval_id, tool_call_id: row.id, decision }
  if (opts?.updatedArgs) payload.updated_args = opts.updatedArgs
  if (opts?.reason) payload.reason = opts.reason
  try {
    await request(path(s) + '/confirm', payload)
    return true
  } catch (e) {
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

async function run(s, message, action, resolutions) {
  if (s.enableUi) warmupOpenBlocksPool()
  const from = message && motionAllowed() && $('main').classList.contains('is-empty')
    ? shell.getBoundingClientRect().top : null
  pending.set(s.id, s)
  s.started = Date.now()
  const topicId = board?.chatSessionId === s.id ? selectedTopic?.id : undefined
  s.busy = true
  const { turn, step, attempt } = s.chat.run || {}
  if (message) {
    s.chat.add('user', { text: message, time: Date.now() })
    s.chat.optimistic = true
  }
  s.chat.ended = false
  s.chat.error = ''
  paint()
  if (from !== null) reveal(shell, `translateY(${from - shell.getBoundingClientRect().top}px)`, 340)
  if (message && motionAllowed()) {
    const bubble = $('#messages > .user:last-child .messageWrap')
    if (bubble) reveal(bubble, 'translateY(10px) scale(.96)', 230)
  }
  if (message) stageLatestTurn()
  else bottom()
  sessionList()
  try {
    const body = message
      ? await request(path(s) + '/prompt', { message, topicId }, crypto.randomUUID())
      : await request(path(s) + '/resume', {
          turn, step, attempt, action,
          ...(resolutions?.length && { resolutions }),
        })
    await readEvents(body, (event, data) => receive(s, event, data))
    if (!s.chat.ended) throw Error(s.chat.error || '连接中断，正在同步会话')
    if (current === s && (!message || ['failed', 'interrupted', 'aborted', 'paused'].includes(s.chat.run?.status))) await sync(s)
  } catch (e) {
    toast(e.message)
    await sync(s)
    if (current === s && message && !input.value && !s.busy && s.chat.run?.turn === turn) {
      input.value = message
      input.oninput()
    }
  } finally {
    s.busy = !s.chat.ended && !s.unavailable
    if (!s.busy) {
      feed.finish(s)
      pending.delete(s.id)
    }
    s.stopping = false
    if (current === s) paint()
    refresh(s.id === board?.chatSessionId)
  }
}

async function enqueue(kind, message) {
  const s = current
  const turn = s.chat.run?.turn
  const correcting = !s.busy && kind === 'steer' && s.chat.run?.endReason === 'loop_guard'
  if (!message || !turn || s.sending || (!s.busy && !correcting) || s.stopping) return false
  const last = s.submission
  const key = last?.turn === turn && last.kind === kind && last.message === message ? last.key : crypto.randomUUID()
  s.submission = { key, turn, kind, message }
  s.sending = true
  controls()
  try {
    const submit = () => request(path(s) + '/' + kind, { message, turn }, key)
    const receipt = await submit().catch(err => {
      if (err instanceof TypeError) return submit()
      throw err
    })
    s.submission = null
    s.chat.queued(receipt, message)
    if (s === current && composeOutgoingMessage(input.value.trim()) === message) {
      input.value = ''
      clearAttachments()
      input.oninput()
    }
    return true
  } catch (err) {
    if (s === current) toast(err.message)
    return false
  } finally {
    s.sending = false
    if (s === current) paint()
  }
}

$('#resume').onclick = async () => {
  const s = current
  const cursor = s.chat.run
  if (s.busy || s.sending || !canResume(cursor)) return
  if (cursor.endReason === 'loop_guard' && (input.value.trim() || attachments.length)) {
    const msg = composeOutgoingMessage(input.value.trim())
    if (!await enqueue('steer', msg) || s !== current || s.chat.run !== cursor) return
  }
  run(current, null, cursor.status === 'incomplete' ? 'continue' : undefined)
}
$('#regenerate').onclick = () => {
  if (!current.busy && current.chat.run?.status === 'incomplete' && canResume(current.chat.run)) {
    run(current, null, 'regenerate')
  }
}

$('#composer').onsubmit = async e => {
  e.preventDefault()
  if (send.disabled) return
  let s = current
  const reply = hitl.reply
  if (reply) return reply.field.value.trim() ? reply.submit() : stop(s)
  const message = composeOutgoingMessage(input.value.trim())
  if (s.busy && !message) return stop(s)
  if (s.chat.run?.endReason === 'loop_guard') return $('#resume').click()
  if (!message) return
  if (s.busy) {
    await enqueue('steer', message)
    return
  }

  if (!s.id) {
    creating = true
    input.readOnly = true
    controls()
    try {
      const name = [...message.split('\n')[0]].slice(0, 32).join('')
      const data = await request('/sessions', {
        name,
        permissionMode,
        enableUi: true,
        enableWebTools: health.web_tools_ready !== false,
      })
      if (current !== s) return refresh()
      s = {
        ...newChat(),
        id: data.id,
        title: name,
        permissionMode: data.permissionMode || permissionMode,
        enableUi: Boolean(data.enableUi),
        uiStore: uiStoreFor(data),
      }
      select(s)
    } catch (e) { toast(e.message); return }
    finally { creating = false; input.readOnly = false; controls() }
  }
  input.value = ''
  clearAttachments()
  input.oninput()
  run(s, message)
}

async function init() {
  select(newChat())
  current.loading = true
  controls()
  try {
    health = await request('/health')
    $('#menuMemory').hidden = health.memory_enabled === false
    workspace.loadApps()
    workspace.connection(true)
    controls()
    await refresh(true)
    if (board) document.body.classList.add('timelineReady')
    else { current.loading = false; controls() }
  } catch {
    current.loading = false
    controls()
    workspace.connection(false)
  }
}

function navigateHash() {
  const h = location.hash
  if (h.startsWith('#session/')) {
    const id = decodeURIComponent(h.slice(9))
    if (id && current?.id !== id) openSession(id)
  } else if (!h) start()
}
window.addEventListener('hashchange', navigateHash)
const route = location.hash
await init()
if (route.startsWith('#session/')) openSession(decodeURIComponent(route.slice(9)))
else start()
