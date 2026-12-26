import { Conversation, canReconcile, canResume, readEvents, userText, active } from './events.mjs'
import { $, el, button, icon } from './dom.mjs'
import { mountWorkspace } from './workspace.mjs'
import { TaskFeed, taskLabels } from './timeline.mjs'
import { toast, dismissToast, formatError, transcript, showRecovery, usageLabel, guardLabel } from './view.mjs'
import { createHitlDock, openReconcileModal } from './hitl.mjs'
import { createSettingsModal, normalizePermMode, permissionModeMeta } from './settings.mjs'
import { createUIStateStore } from './ui/state.mjs'
import { warmupOpenBlocksPool } from './ui/openblocks_pool.mjs'
import * as openblocks from './vendor/openblocks/web.mjs'

const input = $('#prompt'), send = $('#send'), scroll = $('#scroll'), dialog = $('dialog')

let collapseActivity = (() => {
  try { return localStorage.getItem('xgbot.collapseActivity') !== 'false' }
  catch { return true }
})()
let enableUiPref = (() => {
  try { return localStorage.getItem('xgbot.enableUi') !== 'false' }
  catch { return true }
})()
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
let sessions = [], health = {}, providerState = null, level
let current, pinned = true, creating = false, lastSessionsSig = ''
let frame, waitingSince, activePopover = null
let attachments = [] // { id, name, kind: 'text'|'image', size, text?, previewUrl? }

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
  if (node.ariaLabel && !node.dataset.tip && !node.title) node.title = node.ariaLabel
}

function buildSegmented(items, currentValue, onChange) {
  const wrap = el('div', 'buiSegmented')
  for (const item of items) {
    const b = button(item.label, () => onChange(item.id), 'buiSegItem' + (item.id === currentValue ? ' active' : ''))
    b.type = 'button'
    wrap.append(b)
  }
  return wrap
}

function buildSwitch(checked, onToggle, label) {
  const btn = el('button', 'buiSwitch')
  btn.type = 'button'
  btn.setAttribute('role', 'switch')
  btn.setAttribute('aria-checked', String(checked))
  btn.setAttribute('aria-label', label)
  const thumb = el('span', 'buiSwitchThumb')
  thumb.append(el('i'))
  btn.append(thumb)
  btn.onclick = () => onToggle(!checked)
  return btn
}

function modal(name, ...nodes) {
  closePopovers()
  dialog.classList.remove('settingsModal')
  $('dialog h2').textContent = name
  $('#dialogBody').replaceChildren(...nodes)
  dialog.showModal()
}
$('dialog .icon').onclick = () => dialog.close()
dialog.onclose = () => {
  if (!dialog.open) {
    dialog.classList.remove('settingsModal')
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
  if (panel) {
    panel.dataset.state = 'exiting'
    setTimeout(() => {
      if (panel.dataset.state === 'exiting') {
        panel.hidden = true
        delete panel.dataset.state
      }
    }, 150)
  }
}

function togglePopover(panel, trigger) {
  dismissToast()
  if (activePopover?.panel === panel) {
    closePopovers()
    return false
  }
  closePopovers()
  panel.dataset.placement = 'bottom'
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

const render = transcript($('#messages'), scroll, decide, {
  openblocks,
  onDraft: fillDraftFromUi,
  onAsk: askFromUi,
  onDocument: (title, text) => workspace.preview(title, text),
  openTask: id => openSession(id),
  isActivityCollapsed: () => collapseActivity,
  isAdvancedUiEnabled: () => advancedUiPref,
})

const hitl = createHitlDock({
  decide,
  onReconcile: s => openReconcileModal(s, {
    modal,
    dialog,
    getCurrent: () => current,
    onSubmit: (sess, resolutions) => run(sess, null, undefined, resolutions),
  }),
})

function syncProviderSnapshot(snap) {
  if (!snap) return
  providerState = snap
  health.provider = snap.activeProvider
  health.model = snap.activeModel
  health.api = snap.activeApi
  health.base_url = snap.activeBaseUrl
  health.active_provider_id = snap.activeId
  controls()
  request('/health').then(h => {
    health = h
    controls()
  }).catch(() => {})
}

async function setPermissionMode(nextId, onDone) {
  const canonical = normalizePermMode(nextId)
  permissionMode = canonical
  try { localStorage.setItem('xgbot.permissionMode', canonical) } catch { /* ignore */ }
  const s = current
  if (s?.id) {
    try {
      const res = await request(path(s) + '/permission-mode', { permissionMode: canonical }, undefined, 'PUT')
      s.permissionMode = normalizePermMode(res.permissionMode || canonical)
    } catch (e) {
      toast(e.message)
      return
    }
  }
  controls()
  onDone?.()
  toast(`确认偏好已切换为「${permissionModeMeta(canonical).label}」`)
}

function sidebar(open) {
  if (open && smallScreen.matches) workspace.profile(false)
  document.body.classList.toggle('drawer', open)
  $('#sidebar').inert = !open
  $('#chatToggle').setAttribute('aria-expanded', String(open))
  if (open) {
    dismissToast()
    $('#historySearch').focus()
  }
}

let openSettings
const workspace = mountWorkspace({
  modal,
  openSettings: tab => openSettings(tab),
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
    health,
    board,
    topicIndex,
    pending,
    cards: feed.cards,
    permission: permissionModeMeta(current?.permissionMode || permissionMode),
  }),
  buildSegmented,
})

openSettings = createSettingsModal({
  dialog,
  request,
  workspace,
  buildSegmented,
  buildSwitch,
  getState: () => ({
    current,
    health,
    providerState,
    permissionMode,
    level,
    collapseActivity,
    enableUiPref,
    advancedUiPref,
  }),
  onPermissionChange: setPermissionMode,
  onProvidersChanged: syncProviderSnapshot,
  onPrefsChange: patch => {
    if ('level' in patch) level = patch.level
    if ('collapseActivity' in patch) {
      collapseActivity = patch.collapseActivity
      try { localStorage.setItem('xgbot.collapseActivity', String(collapseActivity)) } catch {}
      render.sync(current, pinned)
    }
    if ('enableUiPref' in patch) {
      enableUiPref = patch.enableUiPref
      try { localStorage.setItem('xgbot.enableUi', String(enableUiPref)) } catch {}
    }
    if ('advancedUiPref' in patch) {
      advancedUiPref = patch.advancedUiPref
      try { localStorage.setItem('xgbot.advancedUi', String(advancedUiPref)) } catch {}
      paint()
    }
  },
})

$('#shade').onclick = () => { sidebar(false); workspace.profile(false) }
$('#sidebar .fold').onclick = () => sidebar(false)
$('#chatToggle').onclick = () => sidebar($('#sidebar').inert)
$('#historySearch').oninput = () => sessionList($('#sessions'))
smallScreen.onchange = () => sidebar(false)

document.addEventListener('keydown', e => {
  if (e.key === 'Escape') {
    if (activePopover) {
      const { trigger } = activePopover
      closePopovers()
      trigger.focus()
      return
    }
    if (dialog.open) return
    if (!$('#sidebar').inert) sidebar(false)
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
    $('#search').click()
  }
  if ((e.ctrlKey || e.metaKey) && e.shiftKey && e.key.toLowerCase() === 's' && !dialog.open) {
    e.preventDefault()
    closePopovers()
    sidebar($('#sidebar').inert)
  }
})

function confirmDeleteSession(item) {
  const name = nameOf(item)
  const box = el('div', 'confirmDelete')
  box.append(el('p', '', `确定永久删除会话「${name}」及其执行记录？此操作不可撤销。`))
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

function sessionBucket(modified) {
  const now = new Date()
  const todayStart = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime()
  const ts = new Date(modified).getTime()
  if (ts >= todayStart) return '今天'
  if (ts >= todayStart - 86400000) return '昨天'
  if (ts >= todayStart - 7 * 86400000) return '7 天内'
  return '更早'
}

function sessionList(root, query = '', allowDelete = root.id === 'sessions') {
  const isSidebar = root.id === 'sessions'
  if (isSidebar) {
    query = $('#historySearch').value.trim()
    workspace.update()
    const sig = query + '|' + sessions.map(s => `${s.id}:${s.modified}:${nameOf(s)}:${pending.has(s.id) ? 1 : 0}`).join('|') + '||' + (current?.id || '')
    if (sig === lastSessionsSig) return
    lastSessionsSig = sig
  }
  root.replaceChildren()
  const filtered = sessions.filter(item =>
    [nameOf(item), userText(item.firstMessage || '')].some(text => text.toLowerCase().includes(query.toLowerCase())))
  let activeBucket = ''
  for (const item of filtered) {
    if (isSidebar && !query) {
      const bucket = sessionBucket(item.modified)
      if (bucket !== activeBucket) {
        activeBucket = bucket
        root.append(el('div', 'sessionGroupLabel', bucket))
      }
    }
    const name = nameOf(item)
    const b = button('', () => {
      closePopovers()
      if (dialog.open) dialog.close()
      openSession(item.id)
    }, 'session')
    const time = new Date(item.modified)
    const days = Math.floor((Date.now() - time) / 86400000)
    const label = days > 0 ? days + ' 天' : time.toLocaleTimeString('zh-CN', { hour: '2-digit', minute: '2-digit' })
    b.append(el('span', '', name), el('small', pending.has(item.id) ? 'runningTag' : '', pending.has(item.id) ? '运行中' : label))
    if (!isSidebar && item.firstMessage && item.firstMessage !== '(no messages)') {
      const snippet = userText(item.firstMessage)
      if (snippet && snippet !== name) b.append(el('span', 'snippet', snippet.slice(0, 120)))
    }
    b.classList.toggle('selected', item.id === current?.id)
    b.title = name
    if (allowDelete && item.id !== board?.chatSessionId) {
      const row = el('div', 'sessionRow')
      const del = button('', e => { e.stopPropagation(); confirmDeleteSession(item) }, 'icon sessionDel', 'trash')
      del.ariaLabel = del.title = '删除会话'
      row.append(b, del)
      root.append(row)
    } else {
      root.append(b)
    }
  }
  if (!filtered.length) {
    const empty = el('div', 'empty', query ? '没有匹配的会话' : '无近期聊天')
    empty.prepend(icon(query ? 'search' : 'chat'))
    root.append(empty)
  }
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
      request('/schedules').catch(e => { toast('预定任务刷新失败，' + e.message); return null }),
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
    lastSessionsSig = ''
    sessionList($('#sessions'))
    paint()
  } catch (e) { toast(e.message) }
}
$('#refresh').onclick = () => refresh(true)
document.addEventListener('visibilitychange', () => {
  if (board && !document.hidden) refresh(true)
})

$('#account').onclick = () => togglePopover($('#accountMenu'), $('#account'))
$('#settings').onclick = () => { closePopovers(); openSettings('general') }
$('#menuMemory').onclick = () => { closePopovers(); openSettings('memory') }
$('#search').onclick = () => {
  const search = el('input')
  search.placeholder = '搜索聊天标题或首条消息'
  search.type = 'search'
  const list = el('div', 'searchResultsList')
  const box = el('div', 'searchBox')
  const label = el('div', 'searchLabel')
  box.append(icon('search'), search)
  search.oninput = () => {
    const query = search.value.trim()
    label.textContent = query ? '匹配的聊天' : '最近访问'
    sessionList(list, query, false)
  }
  search.onkeydown = e => {
    if (e.key === 'Enter' && !e.isComposing) list.querySelector('button')?.click()
  }
  search.oninput()
  modal('搜索会话', box, label, list)
  search.focus()
}

for (const btn of document.querySelectorAll('.suggestItem')) {
  btn.onclick = () => {
    const prompt = btn.dataset.prompt
    if (input.value.trim()) return fillDraftFromUi(prompt)
    input.value = prompt
    input.oninput()
    input.focus()
  }
}

// Minimal file & image attachment chips
function renderAttachments() {
  const bar = $('#attachments')
  if (!bar) return
  bar.replaceChildren()
  bar.hidden = attachments.length === 0
  for (const att of attachments) {
    const chip = el('div', 'attachChip')
    if (att.kind === 'image' && att.previewUrl) {
      const img = el('img', 'attachThumb')
      img.src = att.previewUrl
      img.alt = att.name
      chip.append(img)
    } else {
      chip.append(icon('file'))
    }
    chip.append(el('span', 'attachName', att.name))
    const rm = button('', () => {
      if (att.previewUrl) URL.revokeObjectURL(att.previewUrl)
      attachments = attachments.filter(a => a.id !== att.id)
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
  for (const att of attachments) {
    if (att.previewUrl) URL.revokeObjectURL(att.previewUrl)
  }
  attachments = []
  renderAttachments()
}

function composeOutgoingMessage(rawText) {
  const parts = []
  for (const att of attachments) {
    if (att.kind === 'text') {
      parts.push(`[附件: ${att.name}]\n\`\`\`\n${att.text}\n\`\`\``)
    } else {
      parts.push(`[图片附件: ${att.name} (${Math.max(1, Math.round(att.size / 1024))} KB)]`)
    }
  }
  if (rawText) parts.push(rawText)
  return parts.join('\n\n')
}

$('#attach').onclick = () => $('#file').click()
$('#file').onchange = async e => {
  const files = [...(e.target.files || [])]
  e.target.value = ''
  if (!files.length) return
  for (const file of files.slice(0, 6)) {
    if (file.type.startsWith('image/')) {
      if (file.size > 10 * 1024 * 1024) { toast(`图片「${file.name}」超过 10 MB 限制`); continue }
      attachments.push({
        id: crypto.randomUUID(),
        name: file.name,
        kind: 'image',
        size: file.size,
        previewUrl: URL.createObjectURL(file),
      })
    } else {
      if (file.size > 200 * 1024) { toast(`文件「${file.name}」超过 200 KB 限制`); continue }
      try {
        const text = await file.text()
        if (text.includes('\0')) { toast(`「${file.name}」不是可读文本文件`); continue }
        attachments.push({ id: crypto.randomUUID(), name: file.name, kind: 'text', size: file.size, text })
      } catch { toast(`无法读取「${file.name}」`) }
    }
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
    btn.hidden = false
  } else {
    const lastAns = render.lastAnswerNode()
    const scrollRect = scroll.getBoundingClientRect()
    const ansRect = lastAns ? lastAns.getBoundingClientRect() : null
    const topOffscreen = Boolean(ansRect && ansRect.top < scrollRect.top + 72 && effectiveScrollHeight > scroll.clientHeight + 80)
    if (topOffscreen) {
      setBottomDir('up')
      btn.hidden = false
    } else {
      btn.hidden = true
    }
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

function controls() {
  const { busy, loading, chat, stopping } = current
  const hasPayload = Boolean(input.value.trim() || attachments.length)
  const showStop = busy && !hasPayload
  const action = showStop ? 'stop' : 'up'
  if (!send.firstChild.classList.contains(action)) send.replaceChildren(icon(action))
  send.ariaLabel = send.title = showStop ? '停止生成' : busy ? '补充指令' : '发送消息'
  const correcting = !busy && chat.run?.endReason === 'loop_guard' && canResume(chat.run)
  const isBlocked = !busy && blocked(chat) && !correcting
  input.disabled = !!(loading || current.unavailable || creating || stopping || isBlocked)
  $('#attach').disabled = input.disabled
  send.disabled = !!(loading || current.unavailable || creating || stopping || (!showStop && (current.sending || !hasPayload || isBlocked)))
  $('#resume').disabled = !!current.sending
  const pendingAsk = chat.rows.some(r => r.kind === 'tool' && r.state === 'approval' && r.name === 'ask_user')
  input.placeholder = correcting ? '输入新指令，回车继续当前任务'
    : pendingAsk ? '可在上方卡片中直接选择或回复'
    : isBlocked ? (chat.run?.needsReview?.length ? '有工具结果待核实，请先点击上方「核实并继续」'
      : chat.run?.status === 'incomplete' ? '回答已截断，请点击上方「继续生成」或「重新生成这一步」'
      : '当前任务已中断，请点击上方按钮继续')
    : busy ? '补充指令，回车自动排队…' : '消息'
  $('#composerShell')?.classList.toggle('is-streaming', Boolean(busy && !chat.rows.some(r => r.kind === 'tool' && r.state === 'approval')))
  workspace.update()
}

input.oninput = () => {
  input.style.height = 'auto'
  if (input.value) input.style.height = input.scrollHeight + 'px'
  controls()
}
input.onkeydown = e => {
  if (e.key === 'Enter' && !e.shiftKey && !e.isComposing && e.keyCode !== 229) {
    e.preventDefault()
    $('#composer').requestSubmit()
  }
}

function taskContext() {
  const task = focusedTask()
  const topic = mainChat() && selectedTopic
  $('#new').hidden = mainChat()
  $('#scopeBar').hidden = !task && !topic
  $('#scopeKind').textContent = task ? '任务' : '主题'
  $('#scopeName').textContent = task?.title || topic?.title || ''
  $('#showBrief').hidden = !task?.topicId
  $('#clearScope').disabled = !!topic && current.busy
  const siblings = [...feed.cards.values()].filter(c => (c.live || c.status === 'review') && c.id !== task?.id)
  const strip = $('#parallel')
  strip.hidden = !siblings.length || (!task && !mainChat())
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
  taskContext()
  showRecovery(chat)
  hitl.render(current)
  const task = focusedTask()
  const blank = !busy && !loading && !visible.length && !chat.error && !run
  const isEmpty = blank && !task
  $('#taskStart').hidden = !blank || !task
  $('#taskStart h2').textContent = task?.title || ''
  $('main')?.classList.toggle('is-empty', isEmpty)
  $('#welcome').hidden = !isEmpty
  $('#welcomeSuggestions').hidden = !isEmpty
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
  const cleanError = formatError(chat.error)
  $('#notice div').textContent = review ? reason : partial
    ? '中断前的回答已单独保留。继续时会使用原输入重新生成这一步。' + (cleanError ? ' ' + cleanError : '')
    : (cleanError || reason)
  $('#resume').hidden = !canResume(run)
  $('#resume').lastChild.textContent = truncated ? '继续生成' : partial ? '重新生成这一步' : '从断点继续'
  $('#reconcile').hidden = !canReconcile(run)
  $('#regenerate').hidden = !truncated || !canResume(run)
  controls()
  syncScrollNav()
}

function updateStatus() {
  if (!waitingSince) return
  const seconds = Math.floor((Date.now() - waitingSince) / 1000)
  const retry = current.chat.run?.retry
  const retryLabel = retry
    ? `模型请求失败${retry.status ? ` (HTTP ${retry.status})` : ''}，等待第 ${retry.attempt} 次重试`
    : ''
  const label = current.loading ? '正在载入会话' : current.stopping ? '正在停止'
    : current.chat.run?.pauseRequested ? '正在等待已启动的操作完成'
    : retry ? retryLabel : '正在思考'
  const statusEl = $('#status')
  if (!statusEl.querySelector('.bui-wave-dots')) {
    const dots = el('span', 'bui-wave-dots')
    dots.setAttribute('aria-hidden', 'true')
    for (let i = 0; i < 9; i++) dots.append(el('i'))
    statusEl.replaceChildren(dots, el('span', 'bui-shimmer-text'), el('small', 'statusTime'))
  }
  statusEl.querySelector('.bui-shimmer-text').textContent = label
  statusEl.querySelector('.statusTime').textContent = seconds ? `${seconds}s` : ''
}
setInterval(updateStatus, 1000)

function schedule() {
  if (!frame) frame = requestAnimationFrame(() => { frame = 0; paint() })
}

function draftFor(id) {
  return id && id === board?.chatSessionId && selectedTopic ? id + '/' + selectedTopic.id : id ?? null
}

function select(s) {
  dismissToast()
  waitingSince = null
  if (current && !current.id && !creating && s.id) drafts.set(null, input.value)
  if (current?.id) {
    if (input.value) drafts.set(draftKey, input.value)
    else drafts.delete(draftKey)
  }
  closePopovers()
  if (dialog.open) dialog.close()
  if (smallScreen.matches) sidebar(false)
  if (current !== s) current?.uiStore?.flush()
  current = s
  hitl.reset()
  $('h1').textContent = s.title
  document.title = s.title + ' · ' + ($('#portraitName')?.textContent || 'XGbot')
  $('#welcome time').textContent = new Date().toLocaleTimeString('zh-CN', { hour: '2-digit', minute: '2-digit' })
  draftKey = draftFor(s.id)
  input.value = drafts.get(draftKey) || ''
  if (!s.id) drafts.delete(null)
  input.oninput()
  sessionList($('#sessions'))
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
    s.enableWebTools = Boolean(data.enableWebTools)
    s.permissionMode = data.permissionMode || ''
    s.busy = !s.chat.ended
    s.level = data.thinkingLevel
    s.model = data.model.id
    s.confirm = data.confirm_tools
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
  try { await request(path(s) + '/confirm', payload) }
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

async function run(s, message, action, resolutions) {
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
  if (message) stageLatestTurn()
  else bottom()
  sessionList($('#sessions'))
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
    if (s === current) {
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
  if (cursor.endReason === 'loop_guard' && input.value.trim()) {
    const msg = composeOutgoingMessage(input.value.trim())
    if (!await enqueue('steer', msg) || s !== current || s.chat.run !== cursor) return
  }
  run(current, null, cursor.status === 'incomplete' ? 'continue' : undefined)
}
$('#reconcile').onclick = () => openReconcileModal(current, {
  modal,
  dialog,
  getCurrent: () => current,
  onSubmit: (sess, resolutions) => run(sess, null, undefined, resolutions),
})
$('#regenerate').onclick = () => {
  if (!current.busy && current.chat.run?.status === 'incomplete' && canResume(current.chat.run)) {
    run(current, null, 'regenerate')
  }
}

$('#composer').onsubmit = async e => {
  e.preventDefault()
  if (send.disabled) return
  let s = current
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
        thinkingLevel: level,
        permissionMode,
        enableUi: enableUiPref,
        enableWebTools: health.web_tools_ready !== false,
      })
      if (current !== s) return refresh()
      s = {
        ...newChat(),
        id: data.id,
        title: name,
        model: data.model,
        level: data.thinkingLevel,
        permissionMode: data.permissionMode || permissionMode,
        confirm: data.confirm_tools || [],
        enableUi: Boolean(data.enableUi),
        uiStore: uiStoreFor(data),
        enableWebTools: Boolean(data.enableWebTools),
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
    const [h, prov] = await Promise.all([request('/health'), request('/providers').catch(() => null)])
    health = h
    if (prov) providerState = prov
    workspace.reloadConnectorsAndRules()
    level = health.thinking_level
    workspace.connection(true)
    controls()
    await refresh(true)
    if (board) document.body.classList.add('timelineReady')
    else { current.loading = false; controls() }
    if (enableUiPref) {
      const kick = () => warmupOpenBlocksPool()
      if (typeof requestIdleCallback === 'function') requestIdleCallback(kick, { timeout: 600 })
      else setTimeout(kick, 120)
    }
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
