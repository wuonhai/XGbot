import { Conversation, buildResolutions, canReconcile, canResume, readEvents, userText, active } from './events.mjs'
import { $, el, button, icon } from './dom.mjs'
import { mountWorkspace } from './workspace.mjs'
import { TaskFeed, taskLabels } from './timeline.mjs'
import { toast, dismissToast, formatError, transcript, showRecovery, usageLabel, guardLabel } from './view.mjs'
import { editPreview, toolRenderer } from './tools.mjs'
import { title, playback } from './demo.mjs'
import { createSyncedStore, UIStateStore } from './ui/state.mjs'
import { warmupOpenBlocksPool } from './ui/openblocks_pool.mjs'
import * as openblocks from './vendor/openblocks/web.mjs'

const input = $('#prompt'), send = $('#send'), scroll = $('#scroll'), dialog = $('dialog')

let composerLabels = (() => {
  try {
    const saved = localStorage.getItem('xgbot.composerLabels')
    return saved === 'icon' ? 'icon' : 'both'
  } catch { return 'both' }
})()

let collapseActivity = (() => {
  try {
    const saved = localStorage.getItem('xgbot.collapseActivity')
    return saved === 'false' ? false : true
  } catch { return true }
})()

let enableUiPref = (() => {
  try {
    const saved = localStorage.getItem('xgbot.enableUi')
    return saved === 'false' ? false : true
  } catch { return true }
})()

let advancedUiPref = (() => {
  try {
    const saved = localStorage.getItem('xgbot.advancedUi')
    return saved === 'false' ? false : true
  } catch { return true }
})()

function applyComposerPrefs() {
  $('#composer')?.classList.toggle('iconOnly', composerLabels === 'icon')
}

function createUiStore(sessionId, initial = {}) {
  if (!sessionId) return new UIStateStore({ initial })
  const url = '/sessions/' + encodeURIComponent(sessionId) + '/ui-state'
  let cache
  try { cache = sessionStorage } catch { /* Cookie/storage restrictions. */ }
  const store = createSyncedStore(sessionId, initial, {
    cache,
    save: patch => request(url, patch, undefined, 'PUT'),
    onPending: () => { if (current?.uiStore === store) showUiStatus() },
    onError: err => toast(err.status === 409 ? '其他页面已更改该值，请核对后重新调整' : '界面状态保存失败：' + err.message),
  })
  store.reload = () => request(url)
  return store
}

function showUiStatus() {
  const mode = $('#uiMode')
  if (!mode) return
  const unavailable = Boolean(current?.preferencesWarning)
  mode.hidden = !unavailable
  mode.title = mode.ariaLabel = unavailable ? '交互状态不可用，点击备份并重置' : ''
  mode.classList.toggle('unavailable', unavailable)
}
window.addEventListener('online', () => current?.uiStore.flush?.())

function fillDraftFromUi(text, mode) {
  // Never discard a handwritten draft, including an unsent inbox instruction.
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
    ? '已填入补充指令草稿，请选择下方队列操作'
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
  if (!current || current.busy || current.loading || current.unavailable || current.demo || creating || isBlocked) {
    return fillDraftFromUi(clean)
  }
  input.value = clean
  input.oninput()
  $('#composer').requestSubmit()
}

async function claimBunnyVerdict(card) {
  if (!card?.bunnyAssignmentId || !card?.bunnyClaimRevision) return
  try {
    await request('/bunny/assignments/' + encodeURIComponent(card.bunnyAssignmentId) + '/claim', {
      expected_revision: card.bunnyClaimRevision,
      approve: true,
    })
    toast('已通过 revision 锁确认验收')
    await refresh(true)
    workspace?.reloadBunny?.()
  } catch (err) {
    toast(err.status === 409 ? '验收版本已过期，请刷新核对' : err.message)
  }
}

const render = transcript($('#messages'), scroll, decide, {
  openblocks,
  onDraft: fillDraftFromUi,
  onAsk: askFromUi,
  onDocument: (title, text) => workspace.preview(title, text),
  openTask: id => openSession(id),
  onClaimVerdict: claimBunnyVerdict,
  isActivityCollapsed: () => collapseActivity,
  isAdvancedUiEnabled: () => advancedUiPref,
})
const smallScreen = matchMedia('(max-width: 760px)')
const pending = new Map()
const feed = new TaskFeed()
let board, topicIndex = { topics: [], pending: 0 }, selectedTopic, draftKey, refreshSeq = 0
const mainChat = () => !!board && current?.id === board.chatSessionId
const focusedTask = () => board?.tasks.find(t => t.sessionId === current?.id)
const drafts = new Map()
let sessions = [], tools = [], health = {}, providerState = null, level, webMode = 'on'
let permissionMode = (() => {
  try {
    const saved = localStorage.getItem('xgbot.permissionMode')
    if (saved === 'yolo' || saved === 'strict' || saved === 'default') return saved
    if (localStorage.getItem('xgbot.approvalPolicy') === 'all') return 'strict'
    return 'default'
  } catch { return 'default' }
})()
let current, pinned = true, creating = false, lastHitlKey = '', lastSessionsSig = ''
let frame, waitingSince, activePopover = null, modelPopoverView = 'slider'
const levels = { off: '即时', minimal: '最低', low: '轻度', medium: '中', high: '高', xhigh: '极高', max: '最大' }
const effortStops = [
  { id: 'off', short: '即时', label: '即时', hint: '' },
  { id: 'low', short: '轻度', label: '轻度', hint: '' },
  { id: 'medium', short: '中', label: '中', hint: '' },
  { id: 'high', short: '高', label: '高', hint: '深度思考 · 用量消耗速度更快' },
  { id: 'xhigh', short: '极高', label: '极高', hint: '深度思考 · 用量消耗速度更快' },
]
function effortIndexOf(lvl) {
  if (lvl === 'off') return 0
  if (lvl === 'minimal' || lvl === 'low') return 1
  if (lvl === 'medium') return 2
  if (lvl === 'xhigh' || lvl === 'max') return 4
  return 3
}
const permissionModes = [
  {
    id: 'default',
    short: '流畅默认',
    label: '流畅默认（推荐）',
    desc: '常规操作与连接器已授权的安全动作自动流畅执行；破坏性命令、工作区外/敏感路径写入、高危外部动作及读取敏感数据后的对外发送会弹窗确认。',
  },
  {
    id: 'strict',
    short: '重要操作均询问',
    label: '重要操作均询问',
    desc: '所有文件修改与终端命令执行前均先向你确认。',
  },
  {
    id: 'yolo',
    short: 'YOLO',
    label: 'YOLO 全自动（开发者）',
    desc: '跳过常规确认，仍保留底层毁灭性命令安全护栏。',
    adminOnly: true,
  },
]
const visiblePermissionModes = () => permissionModes.filter(m => !m.adminOnly || health.admin_mode)
const normalizePermMode = id => {
  if (id === 'yolo') return 'yolo'
  if (id === 'strict') return 'strict'
  return 'default'
}
const permissionModeMeta = id => permissionModes.find(m => m.id === normalizePermMode(id)) || permissionModes[0]
const writeTools = new Set(['write', 'edit', 'bash', 'zsh', 'sh', 'powershell', 'shell', 'tool_hub'])
const path = s => '/sessions/' + encodeURIComponent(s.id)
const newChat = (id = null, uiState = {}) => ({ chat: new Conversation(), title: '新会话', uiStore: createUiStore(id, uiState) })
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
applyComposerPrefs()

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
  controls()
}

// The input bar grows with drafts and pending approvals. Recheck the available room.
function positionMenu() {
  const panel = activePopover?.panel
  if (!panel?.closest('#composer') || !panel.offsetParent) return
  const anchor = panel.offsetParent.getBoundingClientRect()
  const below = window.innerHeight - anchor.bottom - 22
  const above = anchor.top - 22
  const down = below > above
  panel.dataset.placement = down ? 'bottom' : 'top'
  panel.style.setProperty('--room', Math.max(0, down ? below : above) + 'px')
}
window.addEventListener('resize', positionMenu)

function togglePopover(panel, trigger, onOpen) {
  dismissToast()
  if (activePopover?.panel === panel) {
    closePopovers()
    return false
  }
  closePopovers()
  panel.dataset.placement = panel.id === 'accountMenu' ? 'bottom' : 'top'
  onOpen?.()
  panel.hidden = false
  panel.dataset.state = 'entering'
  trigger?.setAttribute('aria-expanded', 'true')
  activePopover = { panel, trigger }
  positionMenu()
  requestAnimationFrame(() => {
    if (activePopover?.panel === panel) panel.dataset.state = 'open'
  })
  controls()
  return true
}

document.addEventListener('pointerdown', e => {
  if (!activePopover) return
  const { panel, trigger } = activePopover
  if (panel.contains(e.target) || trigger?.contains(e.target)) return
  closePopovers()
})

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
const workspace = mountWorkspace({
  modal, openSettings, closePopovers, sidebar, sessionBucket, openSession, request, refresh,
  openTopic: topic => {
    if (pending.has(board.chatSessionId)) return toast('主聊天正在运行，完成后再切换主题')
    selectedTopic = topic
    start()
  },
  state: () => ({ current, health, board, topicIndex, pending, cards:feed.cards,
    permission: permissionModeMeta(current?.permissionMode || permissionMode) }),
  onDraft: fillDraftFromUi, buildSegmented,
})
$('#shade').onclick = () => { sidebar(false); workspace.profile(false) }
$('#sidebar .fold').onclick = () => sidebar(false)
$('#chatToggle').onclick = () => sidebar($('#sidebar').inert)
$('#historySearch').oninput = () => sessionList($('#sessions'))
smallScreen.onchange = () => sidebar(false)
function showTools(open) {
  if (!open) closePopovers()
  $('#toolsBar').hidden = !open
  $('#moreTools').setAttribute('aria-expanded', String(open))
}
$('#moreTools').onclick = () => showTools($('#toolsBar').hidden)
document.addEventListener('keydown', e => {
  if (e.key === 'Escape') {
    if (activePopover) {
      const { trigger } = activePopover
      closePopovers()
      trigger.focus()
      return
    }
    if (dialog.open) return
    if (!$('#toolsBar').hidden) showTools(false)
    else if (!$('#sidebar').inert) sidebar(false)
    else workspace.profile(false)
  }
  if ((e.ctrlKey || e.metaKey) && !dialog.open && [',', '/'].includes(e.key)) {
    e.preventDefault()
    $(e.key === ',' ? '#settings' : '#shortcuts').click()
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
  if ((e.ctrlKey || e.metaKey) && e.shiftKey && e.key.toLowerCase() === 'm' && !dialog.open) {
    e.preventDefault()
    $('#model').click()
  }
})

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
        if (current?.id === item.id) current.uiStore.dispose?.()
        try { sessionStorage.removeItem('xgbot:pending-ui:' + item.id) } catch {}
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
      request('/bot').catch(e => { toast('身份与权限加载失败，' + e.message); return null }),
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
    // The timeline API carries references and execution state only. Reuse
    // the history drawer's existing summaries without opening old sessions.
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
    if (health.web_tools_ready === false) webMode = 'off'
    controls()
  }).catch(() => {})
}

async function setPermissionMode(nextId, onDone) {
  const canonical = normalizePermMode(nextId)
  permissionMode = canonical
  try { localStorage.setItem('xgbot.permissionMode', canonical) } catch { /* ignore */ }
  const s = current
  if (s?.id && !s.demo) {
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
  toast(`权限策略已切换为「${permissionModeMeta(canonical).label}」`)
}

function renderPolicyList(activeMode, onPick) {
  const list = el('div', 'policyList')
  for (const mode of visiblePermissionModes()) {
    const b = button('', () => onPick(mode.id), 'option policyOption' + (mode.id === activeMode ? ' active' : ''))
    b.dataset.mode = mode.id
    const copy = el('span', 'policyCopy')
    copy.append(el('strong', '', mode.label), el('small', '', mode.desc))
    b.append(copy)
    if (mode.id === activeMode) b.append(icon('check'))
    list.append(b)
  }
  return list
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

function openSettings(activeTab = 'general') {
  dismissToast()
  dialog.classList.add('settingsModal')
  $('dialog h2').textContent = '设置'

  const shell = el('div', 'settingsShell')
  const nav = el('nav', 'settingsNav')
  const content = el('div', 'settingsContent')

  const tabs = [
    { id: 'general', label: '通用与交互', glyph: 'sliders' },
    { id: 'permissions', label: '权限策略', glyph: 'shield' },
    { id: 'memory', label: '长期记忆', glyph: 'memory' },
    ...(health.admin_mode ? [{ id: 'tools', label: '服务端工具', glyph: 'blocks' }] : []),
  ]
  if (!tabs.some(t => t.id === activeTab)) activeTab = 'general'

  async function renderTab(tabId) {
    activeTab = tabId
    for (const btn of nav.querySelectorAll('button')) {
      btn.classList.toggle('active', btn.dataset.tab === tabId)
    }
    content.replaceChildren()

    if (tabId === 'general') {
      const card = el('div', 'settingsCard')

      const row1 = el('div', 'settingsRow')
      const copy1 = el('div', 'settingsRowCopy')
      copy1.append(
        el('strong', '', '输入框功能按钮显示'),
        el('small', '', '选择「联网搜索」等工具按钮显示为图标加名称，或仅显示紧凑图标。'),
      )
      row1.append(copy1, buildSegmented(
        [{ id: 'both', label: '图标 + 名称' }, { id: 'icon', label: '仅图标' }],
        composerLabels,
        next => {
          composerLabels = next
          try { localStorage.setItem('xgbot.composerLabels', next) } catch { /* ignore */ }
          applyComposerPrefs()
          renderTab('general')
        },
      ))

      const row2 = el('div', 'settingsRow')
      const copy2 = el('div', 'settingsRowCopy')
      copy2.append(
        el('strong', '', '自动折叠执行过程'),
        el('small', '', '默认将思考与工具调用折叠为单行摘要，点击可按需展开明细。'),
      )
      row2.append(copy2, buildSwitch(collapseActivity, next => {
        collapseActivity = next
        try { localStorage.setItem('xgbot.collapseActivity', String(next)) } catch { /* ignore */ }
        render.sync(current, pinned)
        renderTab('general')
      }, '自动折叠执行过程'))

      const rowUi = el('div', 'settingsRow')
      const copyUi = el('div', 'settingsRowCopy')
      copyUi.append(
        el('strong', '', '交互式回答（OpenBlocks UI）'),
        el('small', '', '在新会话中启用沙箱化交互图表与参数试算块；关闭后仅显示标准 Markdown。'),
      )
      rowUi.append(copyUi, buildSwitch(enableUiPref, next => {
        enableUiPref = next
        try { localStorage.setItem('xgbot.enableUi', String(next)) } catch { /* ignore */ }
        renderTab('general')
      }, '交互式回答（OpenBlocks UI）'))

      const rowAdv = el('div', 'settingsRow')
      const copyAdv = el('div', 'settingsRowCopy')
      copyAdv.append(
        el('strong', '', '高级可视化沙箱（可选）'),
        el('small', '', '允许在隔离无网络沙箱中渲染流程图、饼图、雷达图等 html-widget 块，支持 SVG/PNG/HTML 导出。'),
      )
      rowAdv.append(copyAdv, buildSwitch(advancedUiPref, next => {
        advancedUiPref = next
        try { localStorage.setItem('xgbot.advancedUi', String(next)) } catch { /* ignore */ }
        paint()
        renderTab('general')
      }, '高级可视化沙箱（可选）'))

      const row3 = el('div', 'settingsRow')
      const copy3 = el('div', 'settingsRowCopy')
      copy3.append(
        el('strong', '', '本地工具调用演示'),
        el('small', '', '在不消耗模型额度的情况下体验折叠执行轨迹、审批卡片与交互式 OpenBlocks UI。'),
      )
      row3.append(copy3, button('播放演示', () => {
        dialog.close()
        play()
      }, 'secondaryBtn'))

      card.append(workspace.appearance(), row1, row2, rowUi, rowAdv, row3)
      content.append(el('div', 'settingsSectionHead', '通用与交互'), card)
      return
    }

    if (tabId === 'permissions') {
      const activeMode = current?.id ? normalizePermMode(current.permissionMode || permissionMode) : permissionMode
      const group = el('div', 'settingsGroup')
      group.append(
        el('div', 'settingsSectionHead', '工具权限策略'),
        el('p', 'settingsDesc', '可点输入框左侧的加号切换；智能默认自动放行常见只读、工作区读写与本地测试命令，避免频繁点击确认。'),
        renderPolicyList(activeMode, id => setPermissionMode(id, () => renderTab('permissions'))),
      )
      content.append(group)
      return
    }

    if (tabId === 'memory') {
      content.append(
        el('div', 'settingsSectionHead', '长期记忆'),
        el('p', 'settingsDesc', '对话结束后会自动提炼值得长期记住的偏好与关键事实，并在新会话中自动参考；你也可以直接用一句话补充或随时遗忘。'),
      )
      if (health.memory_enabled === false) {
        content.append(el('p', 'empty', '当前未启用长期记忆（移除启动参数 --no-memory 即可开启）。'))
        return
      }

      // Single natural-language quick remember input (zero developer fields!)
      const quickForm = el('form', 'memoryQuickAdd')
      const quickInput = el('input')
      quickInput.type = 'text'
      quickInput.maxLength = 300
      quickInput.placeholder = '告诉 XGbot 一条需要长期记住的偏好或事实，例如：回复优先使用中文，代码默认保留类型注解'
      const quickBtn = button('记住', null, 'btnPrimary')
      quickBtn.type = 'submit'
      quickBtn.disabled = true
      quickInput.oninput = () => { quickBtn.disabled = !quickInput.value.trim() }
      quickForm.append(quickInput, quickBtn)

      // Compact search + quiet status & organize toolbar
      const toolbar = el('div', 'memoryToolbar')
      const search = el('input', 'memorySearch')
      search.type = 'search'
      search.placeholder = '搜索已记住的内容'
      const statusText = el('span', 'memoryStatus', '')
      const organizeBtn = button('归并整理', async () => {
        organizeBtn.disabled = true
        organizeBtn.replaceChildren(icon('refresh'), '整理中…')
        try {
          const res = await request('/memories/consolidate', {}, undefined, 'POST')
          toast(res?.run?.summary || '已完成记忆归并')
          renderOverview(res, search.value.trim())
        } catch (e) {
          toast(e.message)
        } finally {
          organizeBtn.disabled = false
          organizeBtn.replaceChildren(icon('refresh'), '归并整理')
        }
      }, 'memoryCleanBtn', 'refresh')
      organizeBtn.type = 'button'
      organizeBtn.dataset.action = 'consolidate-memory'
      organizeBtn.hidden = true
      const rightTools = el('div', 'memoryToolbarRight')
      rightTools.append(statusText, organizeBtn)
      toolbar.append(search, rightTools)

      const list = el('div', 'memoryUnifiedList')

      function fmtMemDate(ms) {
        if (!ms) return ''
        const d = new Date(ms)
        return `${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`
      }

      function renderOverview(data, q = '') {
        const topics = Array.isArray(data?.topics) ? data.topics : []
        const inbox = Array.isArray(data?.inbox) ? data.inbox : []
        const legacy = Array.isArray(data?.legacy) ? data.legacy : []
        const total = topics.length + inbox.length + legacy.length

        const parts = [`已记住 ${topics.length + legacy.length} 条`]
        if (inbox.length > 0) parts.push(`${inbox.length} 条待归并`)
        statusText.textContent = parts.join(' · ')
        organizeBtn.hidden = inbox.length === 0 && topics.length === 0
        organizeBtn.classList.toggle('hasPending', inbox.length > 0)

        list.replaceChildren()
        if (!total) {
          list.append(el('p', 'empty', q
            ? '没有找到匹配的记忆内容'
            : '还没有记住任何内容。正常聊天时会自动总结重要信息，你也可以在上方直接输入一句话让我记住。'))
          return
        }

        // 1. Pending fresh notes in inbox/
        for (const obs of inbox) {
          const item = el('div', 'memoryItem pending')
          item.dataset.inboxId = obs.id
          const head = el('div', 'memoryItemHead')
          const meta = el('div', 'memoryItemMeta')
          const tagLabel = obs.action === 'forget' ? '待遗忘' : obs.action === 'correct' ? '待更正' : '刚记录'
          meta.append(
            el('span', 'memTag pending', tagLabel),
            obs.topicHint ? el('strong', '', obs.topicHint) : '',
            el('small', '', fmtMemDate(obs.createdAt)),
          )
          const forgetBtn = button('遗忘', async () => {
            forgetBtn.disabled = true
            try {
              const res = await request('/memories/inbox/' + encodeURIComponent(obs.id), undefined, undefined, 'DELETE')
              toast('已遗忘该条记忆')
              renderOverview(res, search.value.trim())
            } catch (e) {
              toast(e.message)
              forgetBtn.disabled = false
            }
          }, 'memoryForgetBtn')
          forgetBtn.type = 'button'
          head.append(meta, forgetBtn)
          item.append(head, el('p', 'memoryItemText', obs.statement))
          list.append(item)
        }

        // 2. Curated long-term topics
        for (const topic of topics) {
          const item = el('div', 'memoryItem topic')
          item.dataset.slug = topic.slug
          const head = el('div', 'memoryItemHead')
          const meta = el('div', 'memoryItemMeta')
          meta.append(el('strong', '', topic.title), el('small', '', fmtMemDate(topic.updatedAt)))
          const forgetBtn = button('遗忘', async () => {
            forgetBtn.disabled = true
            try {
              const res = await request('/memories/topics/' + encodeURIComponent(topic.slug), undefined, undefined, 'DELETE')
              toast(`已遗忘「${topic.title}」`)
              renderOverview(res, search.value.trim())
            } catch (e) {
              toast(e.message)
              forgetBtn.disabled = false
            }
          }, 'memoryForgetBtn')
          forgetBtn.type = 'button'
          head.append(meta, forgetBtn)
          item.append(head)
          if (topic.summary) item.append(el('p', 'memoryItemSummary', topic.summary))
          if (topic.content && topic.content.trim() && topic.content.trim() !== topic.summary) {
            const detail = el('details', 'memoryDetail')
            detail.append(el('summary', '', '查看完整内容'), el('div', 'memoryDetailBody', topic.content))
            item.append(detail)
          }
          list.append(item)
        }

        // 3. Legacy KV entries folded seamlessly if any exist
        for (const kv of legacy) {
          const item = el('div', 'memoryItem legacy')
          const head = el('div', 'memoryItemHead')
          const meta = el('div', 'memoryItemMeta')
          meta.append(el('strong', '', kv.key))
          const forgetBtn = button('遗忘', async () => {
            forgetBtn.disabled = true
            try {
              await request('/memories/' + encodeURIComponent(kv.key), { revision: kv.revision }, undefined, 'DELETE')
              toast('已遗忘该条记忆')
              await loadOverview(search.value.trim())
            } catch (e) {
              toast(e.message)
              forgetBtn.disabled = false
            }
          }, 'memoryForgetBtn')
          forgetBtn.type = 'button'
          head.append(meta, forgetBtn)
          item.append(head, el('p', 'memoryItemSummary', kv.value))
          list.append(item)
        }
      }

      async function loadOverview(q = '') {
        list.replaceChildren(el('p', 'empty', '加载中…'))
        try {
          const data = await request('/memories/overview?q=' + encodeURIComponent(q))
          renderOverview(data, q)
        } catch (e) {
          list.replaceChildren(el('p', 'empty', e.status === 404 ? '当前未启用长期记忆' : e.message))
        }
      }

      quickForm.onsubmit = async e => {
        e.preventDefault()
        const statement = quickInput.value.trim()
        if (!statement) return
        quickBtn.disabled = true
        try {
          const res = await request('/memories/inbox', { statement, action: 'remember' }, undefined, 'POST')
          quickInput.value = ''
          toast('已记下，将在后台自动归并到长期记忆')
          renderOverview(res, search.value.trim())
        } catch (err) {
          toast(err.message)
        } finally {
          quickBtn.disabled = !quickInput.value.trim()
        }
      }

      let timer
      search.oninput = () => {
        clearTimeout(timer)
        timer = setTimeout(() => loadOverview(search.value.trim()), 180)
      }

      content.append(quickForm, toolbar, list)
      await loadOverview()
      return
    }

    if (tabId === 'tools' && health.admin_mode) {
      content.append(
        el('div', 'settingsSectionHead', `服务端已挂载工具（${tools.length} · 管理员视图）`),
        el('p', 'settingsDesc', '仅在服务端开启 --admin 管理员模式时可见，普通用户界面自动隐藏。'),
      )
      const list = el('div', 'toolList')
      const activeMode = current.permissionMode || permissionMode
      const approval = current.confirm ?? []
      for (const tool of tools) {
        const item = el('details')
        const head = el('summary', '', tool.name)
        if (tool.requires_confirmation || approval.includes(tool.name)) {
          head.append(el('small', 'tag', '需审批'))
        } else if (writeTools.has(tool.name)) {
          head.append(el('small', 'tag', activeMode === 'yolo' ? 'YOLO 放行' : activeMode === 'strict' ? '需审批' : '智能默认'))
        }
        item.append(head, el('p', '', tool.description))
        list.append(item)
      }
      if (!tools.length) list.textContent = '服务端未列出可用工具'
      content.append(list)
    }
  }

  for (const tab of tabs) {
    const b = button(tab.label, () => renderTab(tab.id), 'settingsNavItem', tab.glyph)
    b.dataset.tab = tab.id
    nav.append(b)
  }

  shell.append(nav, content)
  $('#dialogBody').replaceChildren(shell)
  if (!dialog.open) dialog.showModal()
  renderTab(activeTab)
}

$('#account').onclick = () => {
  togglePopover($('#accountMenu'), $('#account'))
}
$('#settings').onclick = () => {
  closePopovers()
  openSettings('general')
}
$('#menuMemory').onclick = () => {
  closePopovers()
  openSettings('memory')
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

$('#outline').onclick = () => {
  const list = el('div', 'searchResultsList')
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
        pinned = false
        render.jump(index)
        requestAnimationFrame(syncScrollNav)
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

// Video 2 immersive 2-stage anchored Model & Effort Slider Popover (no keys exposed).
function renderModelPopover() {
  const pop = $('#modelPopover')
  const locked = Boolean(current.id) || creating
  const modelName = current.model || health.model || '默认模型'
  const currentLvl = current.level ?? level ?? 'high'
  const stopIdx = effortIndexOf(currentLvl)
  const stop = effortStops[stopIdx]
  pop.replaceChildren()

  if (modelPopoverView === 'models') {
    const wrap = el('div', 'mpModelsPane')
    const head = el('div', 'mpModelsHead')
    const back = button('', () => {
      modelPopoverView = 'slider'
      renderModelPopover()
    }, 'icon mpBackBtn', 'arrowLeft')
    back.ariaLabel = back.title = '返回思考强度'
    head.append(back, el('span', 'mpModelsTitle', '选择模型'))
    wrap.append(head)

    const list = el('div', 'mpModelsList')
    const providers = providerState?.providers?.length ? providerState.providers : [{ id: 'default', name: '默认', model: modelName, active: true }]
    for (const p of providers) {
      const isSelected = Boolean(p.active) || providers.length === 1
      const row = button('', async () => {
        if (locked || p.active || providers.length <= 1) {
          modelPopoverView = 'slider'
          renderModelPopover()
          return
        }
        try {
          const snap = await request('/providers/active', { id: p.id }, undefined, 'PUT')
          syncProviderSnapshot(snap)
          toast(`已切换模型为「${p.model}」`)
          modelPopoverView = 'slider'
          renderModelPopover()
        } catch (err) { toast(err.message) }
      }, 'mpModelRow' + (isSelected ? ' active' : ''))
      row.disabled = locked && !isSelected
      const copy = el('span', 'mpModelCopy')
      copy.append(el('strong', '', p.name || p.model), el('small', '', p.model))
      const dot = el('span', 'buiRadioDot' + (isSelected ? ' checked' : ''))
      row.append(copy, dot)
      list.append(row)
    }
    wrap.append(list)
    if (locked) wrap.append(el('div', 'mpHint show', '当前会话已固定，可在新会话更改'))
    pop.append(wrap)
    return
  }

  // Stage 1: Compact Effort Slider View (exact Video 2 aesthetic + tactile liquid fill)
  const wrap = el('div', 'mpSliderPane')
  const headerBtn = button('', () => {
    modelPopoverView = 'models'
    renderModelPopover()
  }, 'mpHeaderBtn')
  const labelSpan = el('span', 'mpHeaderText', `${modelName} ${stop.label}`)
  headerBtn.append(labelSpan, icon('chevron'))
  wrap.append(headerBtn)

  const slider = el('div', 'mpSlider' + (locked ? ' locked' : ''))
  slider.setAttribute('role', 'slider')
  slider.tabIndex = locked ? -1 : 0
  slider.setAttribute('aria-label', '思考强度')
  slider.setAttribute('aria-valuemin', '0')
  slider.setAttribute('aria-valuemax', String(effortStops.length - 1))
  slider.setAttribute('aria-valuenow', String(stopIdx))
  slider.setAttribute('aria-valuetext', stop.label)

  const fill = el('div', 'mpFill')
  const stopsRow = el('div', 'mpStops')
  const stopDots = effortStops.map((s, idx) => {
    const dot = el('span', 'mpStopDot')
    dot.dataset.idx = String(idx)
    stopsRow.append(dot)
    return dot
  })
  const thumb = el('div', 'mpThumb')
  slider.append(fill, stopsRow, thumb)

  const hint = el('div', 'mpHint')
  const applyVisualIndex = (idx, animateLabel = false, dragging = false) => {
    const clamped = Math.max(0, Math.min(effortStops.length - 1, idx))
    const pct = clamped / (effortStops.length - 1)
    slider.classList.toggle('dragging', dragging)
    // Track inner width spans from 18px (half of 36px thumb+pad) to calc(100% - 18px)
    thumb.style.left = `calc(${pct * 100}% - ${pct * 28}px + 4px)`
    if (clamped === 0) {
      fill.style.width = '36px'
      fill.style.opacity = '0'
    } else {
      fill.style.width = `calc(${pct * 100}% + ${(1 - pct) * 36}px)`
      fill.style.opacity = '1'
    }
    stopDots.forEach((d, i) => {
      d.classList.toggle('covered', clamped > 0 && i <= clamped)
      d.classList.toggle('current', i === clamped)
    })
    const curStop = effortStops[clamped]
    slider.setAttribute('aria-valuenow', String(clamped))
    slider.setAttribute('aria-valuetext', curStop.label)
    const nextLabel = `${modelName} ${curStop.label}`
    if (labelSpan.textContent !== nextLabel) {
      labelSpan.textContent = nextLabel
      if (animateLabel) {
        labelSpan.classList.remove('swap')
        void labelSpan.offsetWidth
        labelSpan.classList.add('swap')
      }
    }
    const hintText = locked ? '当前会话已固定，可在新会话调整' : curStop.hint
    hint.textContent = hintText
    hint.classList.toggle('show', Boolean(hintText))
  }

  let liveIdx = stopIdx
  applyVisualIndex(liveIdx, false, false)

  if (!locked) {
    const indexFromClientX = clientX => {
      const rect = slider.getBoundingClientRect()
      const pad = 18
      const ratio = Math.max(0, Math.min(1, (clientX - rect.left - pad) / Math.max(1, rect.width - pad * 2)))
      return Math.round(ratio * (effortStops.length - 1))
    }
    const commitIdx = (idx, animate = true) => {
      if (idx === liveIdx) return
      liveIdx = idx
      level = effortStops[idx].id
      applyVisualIndex(idx, animate, true)
      controls()
    }
    let dragging = false
    slider.addEventListener('pointerdown', e => {
      e.preventDefault()
      dragging = true
      slider.setPointerCapture(e.pointerId)
      const next = indexFromClientX(e.clientX)
      if (next !== liveIdx) commitIdx(next, true)
      else applyVisualIndex(liveIdx, false, true)
    })
    slider.addEventListener('pointermove', e => {
      if (!dragging) return
      commitIdx(indexFromClientX(e.clientX), true)
    })
    const endDrag = () => {
      if (!dragging) return
      dragging = false
      applyVisualIndex(liveIdx, false, false)
    }
    slider.addEventListener('pointerup', endDrag)
    slider.addEventListener('pointercancel', endDrag)
    slider.addEventListener('keydown', e => {
      if (e.key === 'ArrowRight' || e.key === 'ArrowUp') {
        e.preventDefault()
        const next = Math.min(effortStops.length - 1, liveIdx + 1)
        commitIdx(next, true)
        applyVisualIndex(next, false, false)
      } else if (e.key === 'ArrowLeft' || e.key === 'ArrowDown') {
        e.preventDefault()
        const next = Math.max(0, liveIdx - 1)
        commitIdx(next, true)
        applyVisualIndex(next, false, false)
      }
    })
  }

  wrap.append(slider, hint)
  pop.append(wrap)
}

$('#model').onclick = () => {
  showTools(true)
  modelPopoverView = 'slider'
  togglePopover($('#modelPopover'), $('#model'), renderModelPopover)
}

function renderPermPopover() {
  const pop = $('#permPopover')
  const activeMode = current?.id ? normalizePermMode(current.permissionMode || permissionMode) : permissionMode
  pop.replaceChildren()
  const head = el('div', 'permPopHead')
  head.append(el('span', '', '确认偏好'), el('small', '', current?.id ? '即时生效' : '新会话默认'))
  const list = el('div', 'permPopList')
  for (const mode of visiblePermissionModes()) {
    const activeItem = mode.id === activeMode
    const row = button('', () => setPermissionMode(mode.id, closePopovers), 'permPopRow' + (activeItem ? ' active' : ''))
    row.dataset.mode = mode.id
    const copy = el('span', 'permPopCopy')
    copy.append(el('strong', '', mode.label), el('small', '', mode.desc))
    const dot = el('span', 'buiRadioDot' + (activeItem ? ' checked' : ''))
    row.append(copy, dot)
    list.append(row)
  }
  pop.append(head, list)
}

$('#permMode').onclick = () => {
  togglePopover($('#permPopover'), $('#permMode'), renderPermPopover)
}

$('#uiMode').onclick = () => {
  const s = current
  if (!s.preferencesWarning) return
  const reset = button('备份并重置交互状态', async () => {
    reset.disabled = true
    try {
      await request(path(s) + '/ui-state', undefined, undefined, 'DELETE')
      if (s !== current) return
      await sync(s)
      if (s === current) dialog.close()
    } catch (err) {
      reset.disabled = false
      if (s === current) toast(err.message)
    }
  }, 'option')
  modal('无法读取交互状态', el('p', '', '重置会保留原文件备份，并清除本页临时调整。会话正文和运行记录不受影响。'), reset)
}

$('#webMode').onclick = () => {
  const s = current
  if (s.id || creating) {
    toast('当前会话的联网状态已固定，可在新会话中切换')
    return
  }
  if (health.web_tools_ready === false) {
    toast('联网搜索暂未就绪，请联系管理员或在设置中检查模型密钥配置')
    return
  }
  webMode = webMode === 'on' ? 'off' : 'on'
  controls()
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

function setBottomDir(dir) {
  const btn = $('#bottom')
  if (btn.dataset.dir === dir) return
  btn.dataset.dir = dir
  btn.replaceChildren(icon(dir === 'up' ? 'up' : 'down'))
  btn.ariaLabel = btn.title = dir === 'up' ? '回到回答开头' : '回到最新消息'
}

let waveItems = []
let waveSig = ''
let waveActiveIdx = -1
let waveRaf = 0

function syncWaveActive() {
  if (!waveItems.length || $('#chatWave').hidden) return
  const scrollTop = scroll.getBoundingClientRect().top + 140
  let nextIdx = 0
  for (let i = 0; i < waveItems.length; i++) {
    const target = waveItems[i].getEl?.()
    if (!target) continue
    if (target.getBoundingClientRect().top <= scrollTop) nextIdx = i
    else break
  }
  if (nextIdx === waveActiveIdx) return
  waveActiveIdx = nextIdx
  const ticks = $('#chatWave').querySelectorAll('.waveTick')
  ticks.forEach((t, i) => {
    t.classList.toggle('active', i === nextIdx)
    if (i === nextIdx) t.setAttribute('aria-current', 'true')
    else t.removeAttribute('aria-current')
  })
}

function syncWave() {
  const rail = $('#chatWave')
  const raw = render.anchors()
  let items = raw
  if (raw.length > 32) {
    items = []
    for (let i = 0; i < 32; i++) {
      items.push(raw[Math.round(i * (raw.length - 1) / 31)])
    }
  }
  if (items.length < 2) {
    waveItems = []
    waveSig = ''
    waveActiveIdx = -1
    rail.hidden = true
    return
  }
  waveItems = items
  rail.hidden = false
  const sig = items.map(a => `${a.id}:${a.label}:${a.text.slice(0, 28)}`).join('|')
  if (sig === waveSig) {
    syncWaveActive()
    return
  }
  waveSig = sig
  waveActiveIdx = -1

  const list = el('div', 'waveList')
  const tip = el('div', 'waveTip')
  tip.hidden = true
  const tipLabel = el('strong', 'waveTipLabel')
  const tipText = el('span', 'waveTipText')
  tip.append(tipLabel, tipText)

  const ticks = items.map((item, idx) => {
    const tick = el('button', 'waveTick')
    tick.type = 'button'
    tick.ariaLabel = `${item.label}：${item.text.slice(0, 48)}`
    tick.append(el('span', 'waveBar'))
    tick.onclick = () => {
      pinned = false
      item.jump()
      waveActiveIdx = -1
      requestAnimationFrame(syncScrollNav)
    }
    tick.onfocus = () => applyWaveFocus(idx, tick)
    list.append(tick)
    return tick
  })

  function applyWaveFocus(focusIdx, activeTick) {
    for (let i = 0; i < ticks.length; i++) {
      const d = i - focusIdx
      const weight = Math.exp(-(d * d) / 2.4)
      ticks[i].style.setProperty('--wave', weight > 0.03 ? weight.toFixed(3) : '0')
    }
    const item = waveItems[Math.round(focusIdx)]
    if (item && activeTick) {
      tipLabel.textContent = item.label
      tipText.textContent = item.text.length > 42 ? item.text.slice(0, 42) + '…' : item.text
      const railRect = rail.getBoundingClientRect()
      const tickRect = activeTick.getBoundingClientRect()
      tip.style.top = `${Math.round(tickRect.top - railRect.top + tickRect.height / 2)}px`
      tip.hidden = false
    }
  }

  function clearWaveFocus() {
    for (const tick of ticks) tick.style.removeProperty('--wave')
    tip.hidden = true
  }

  list.onpointermove = e => {
    const listRect = list.getBoundingClientRect()
    if (!listRect.height) return
    const ratio = Math.max(0, Math.min(1, (e.clientY - listRect.top) / listRect.height))
    const focusIdx = ratio * (ticks.length - 1)
    applyWaveFocus(focusIdx, ticks[Math.round(focusIdx)])
  }
  list.onpointerleave = clearWaveFocus
  list.onfocusout = e => { if (!list.contains(e.relatedTarget)) clearWaveFocus() }

  rail.replaceChildren(tip, list)
  syncWaveActive()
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

// Smoothly elevate the newly asked question + incoming answer into the upper-center
// visual focus zone, then let the answer stream downward calmly without yanking scrollTop;
// once streaming overflows the viewport bottom, #bottom automatically shows the ↓ jump arrow.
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
  if (!stagedTurn) {
    pinned = atBottom
  } else if (atBottom && stagePad === 0 && scroll.scrollTop > 0) {
    // User scrolled all the way to the live tail of an overflowing answer
    pinned = true
  } else {
    pinned = false
  }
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
  if (!waveRaf) {
    waveRaf = requestAnimationFrame(() => {
      waveRaf = 0
      syncWaveActive()
    })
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
  const { id, busy, loading, demo, model, chat, stopping } = current
  const stop = busy && !demo
  const action = stop ? 'stop' : 'up'
  if (!send.firstChild.classList.contains(action)) send.replaceChildren(icon(action))
  send.ariaLabel = send.title = stop ? '停止生成' : '发送消息'
  send.hidden = !stop && !input.value.trim()
  $('#mic').hidden = !send.hidden
  const correcting = !busy && chat.run?.endReason === 'loop_guard' && canResume(chat.run)
  const isBlocked = !stop && blocked(chat) && !correcting
  input.disabled = !!(loading || current.unavailable || creating || stopping || isBlocked)
  send.disabled = !!(loading || current.unavailable || creating || stopping || (!stop && (current.sending || !input.value.trim() || isBlocked)))
  $('#mic').disabled = input.disabled
  $('#resume').disabled = !!current.sending
  const pendingAsk = chat.rows.some(r => r.kind === 'tool' && r.state === 'approval' && r.name === 'ask_user')
  input.placeholder = correcting ? '输入新指令，回车继续当前任务'
    : pendingAsk ? '可在上方临时卡片中直接选择或回复'
    : isBlocked ? (chat.run?.needsReview?.length ? '有工具结果待核实，请先点击上方「核实并继续」'
      : chat.run?.status === 'incomplete' ? '回答已截断，请点击上方「继续生成」或「重新生成这一步」'
      : '当前任务已中断，请点击上方按钮继续')
    : stop ? '补充指令，回车调整当前任务' : demo ? '发消息开始真实会话' : '消息'
  $('#queueActions').hidden = !stop || !input.value.trim() || stopping || chat.run?.status !== 'running'
  $('#interrupt').disabled = !!(current.sending || chat.run?.pauseRequested)
  $('#steer').disabled = $('#followUp').disabled = !!current.sending
  const locked = Boolean(id) || creating
  $('#model').classList.toggle('locked', locked)
  const webBtn = $('#webMode')
  const webOn = id ? Boolean(current.enableWebTools) : (webMode === 'on' && health.web_tools_ready !== false)
  webBtn.classList.toggle('locked', locked)
  webBtn.setAttribute('aria-checked', String(webOn))
  webBtn.title = id
    ? (webOn ? '当前会话已开启联网搜索' : '当前会话未开启联网搜索')
    : (health.web_tools_ready === false ? '联网搜索暂未就绪' : (webOn ? '联网搜索已开启（点击关闭）' : '点击开启联网搜索'))
  $('#webMode .ctrlLabel').textContent = !id && health.web_tools_ready === false ? '联网未就绪' : '联网搜索'
  const permBtn = $('#permMode')
  if (permBtn) {
    const activePerm = id ? normalizePermMode(current.permissionMode || permissionMode) : permissionMode
    const meta = permissionModeMeta(activePerm)
    permBtn.dataset.mode = meta.id
    permBtn.title = `权限策略：${meta.label}（点击切换）`
    permBtn.querySelector('.permLabel').textContent = meta.short
  }
  showUiStatus()
  const caution = current.preferencesWarning || permBtn.dataset.mode === 'yolo'
  $('#moreTools').classList.toggle('caution', Boolean(caution))
  $('#moreTools').title = current.preferencesWarning ? '交互状态异常，展开工具栏查看'
    : caution ? '当前权限模式为 YOLO，展开工具栏查看' : '附件与工具'
  workspace.update()
  const activeEffort = effortStops[effortIndexOf(current.level ?? level ?? 'high')]
  const modelOpen = activePopover?.panel === $('#modelPopover')
  const modelLabel = $('#model .modelBtnLabel')
  if (modelLabel) {
    const label = `${model || health.model || '默认模型'} · ${activeEffort.short}`
    modelLabel.textContent = modelOpen ? '选择模型' : label
    modelLabel.title = label
  }
  const run = chat.run
  $('#pause').hidden = !stop || run?.status !== 'running'
  $('#pause').disabled = !!(current.pausing || stopping || run?.pauseRequested)
  $('#pause').textContent = run?.pauseRequested ? '收尾中' : '暂停'
  $('#composerShell')?.classList.toggle('is-streaming', Boolean(stop && !chat.rows.some(r => r.kind === 'tool' && r.state === 'approval')))
  const meter = $('#meter')
  const showMeter = Boolean(run || current.budget)
  meter.hidden = !showMeter
  if (showMeter) {
    $('#budget').hidden = !!(busy || loading || creating || blocked(chat))
    $('#budget').textContent = current.budget ? '预算已设置' : '运行预算'
    $('#meter span').textContent = run?.usage ? usageLabel(run) : run ? run.turn + ' 轮 ' + run.step + ' 步' : '已设定预算'
  }
}
input.oninput = () => {
  input.style.height = 'auto'
  if (input.value) input.style.height = input.scrollHeight + 'px'
  controls()
}
input.onkeydown = e => {
  if (e.key === 'Enter' && !e.shiftKey && !e.isComposing && e.keyCode !== 229) {
    e.preventDefault()
    if (!current.busy || current.demo) $('#composer').requestSubmit()
    else if (!$('#queueActions').hidden) $('#steer').click()
  }
}

function shortTargetName(row) {
  const args = row.args || {}
  const name = String(row.name || '').toLowerCase()
  if (['bash', 'zsh', 'sh', 'powershell', 'shell'].includes(name) && typeof args.command === 'string') {
    const cmd = args.command.replace(/\s+/g, ' ').trim()
    return cmd.length > 48 ? cmd.slice(0, 48) + '…' : cmd
  }
  if (typeof args.path === 'string' && args.path) {
    const parts = args.path.split(/[\\/]/)
    return parts.at(-1) || args.path
  }
  return ''
}

function buildHitlDetails(row) {
  const args = row.args || {}
  const name = String(row.name || '').toLowerCase()
  const wrap = el('div', 'hitlDetailsBody')
  if (['bash', 'zsh', 'sh', 'powershell', 'shell'].includes(name) && typeof args.command === 'string') {
    wrap.append(el('pre', 'hitlCmd', '$ ' + args.command))
    return wrap
  }
  if (name === 'edit') {
    if (args.path) wrap.append(el('div', 'hitlPath', args.path))
    const edits = editPreview(args)
    if (edits.length) {
      const diff = el('div', 'hitlDiff')
      for (const line of edits.flat().slice(0, 14)) {
        diff.append(el('div', line.startsWith('+') ? 'added' : line.startsWith('-') ? 'removed' : '', line))
      }
      wrap.append(diff)
    }
    return wrap
  }
  if (name === 'write') {
    if (args.path) wrap.append(el('div', 'hitlPath', args.path))
    if (typeof args.content === 'string' && args.content) {
      const lines = args.content.split(/\r?\n/)
      const snippet = lines.slice(0, 8).join('\n') + (lines.length > 8 ? `\n… 共 ${lines.length} 行` : '')
      wrap.append(el('pre', 'hitlCmd', snippet))
    }
    return wrap
  }
  wrap.append(el('pre', 'hitlCmd', JSON.stringify(args, null, 2).slice(0, 420)))
  return wrap
}

let leavingAskKey = ''
const askDrafts = new Map()

function parseAskOption(raw) {
  const m = /^(.*?)\s*[(（]\s*(?:推荐|recommended)\s*[)）]\s*$/i.exec(raw)
  if (!m) return { raw, label: raw, recommended: false }
  const clean = m[1].trim() || raw
  return { raw, label: clean, recommended: true }
}

window.addEventListener('keydown', e => {
  if (e.metaKey || e.ctrlKey || e.altKey) return
  if (document.querySelector('dialog[open]')) return
  const active = document.activeElement
  if (active && (active.tagName === 'INPUT' || active.tagName === 'TEXTAREA' || active.tagName === 'SELECT' || active.isContentEditable)) {
    return
  }
  const card = document.querySelector('#hitlDock:not([hidden]) .askCard:not(.is-leaving)')
  if (!card) return
  if (e.key === 'Escape') {
    const dismiss = card.querySelector('.askDismiss')
    if (dismiss && !dismiss.disabled) {
      e.preventDefault()
      dismiss.click()
    }
    return
  }
  if (/^[1-8]$/.test(e.key)) {
    const idx = Number(e.key) - 1
    const btns = card.querySelectorAll('.askOption')
    if (btns[idx] && !btns[idx].disabled) {
      e.preventDefault()
      btns[idx].click()
    }
  }
})

function animateAskCardOut(card, dock, onDone) {
  if (!card || card.classList.contains('is-leaving')) return
  const reduced = matchMedia('(prefers-reduced-motion: reduce)').matches
  if (reduced) {
    onDone?.()
    return
  }
  card.classList.add('is-leaving')
  setTimeout(() => {
    if (dock && !dock.querySelector('.hitlCard:not(.is-leaving)')) {
      dock.hidden = true
      dock.replaceChildren()
    }
    onDone?.()
  }, 240)
}

function buildAskUserCard(row, totalPending, dock) {
  const args = row.args || {}
  const question = String(args.question || '请补充你的选择或信息').trim()
  const detail = String(args.detail || '').trim()
  const options = Array.isArray(args.options)
    ? args.options.map(v => String(v ?? '').trim()).filter(Boolean).slice(0, 8)
    : []
  const multi = Boolean(args.multi_select)
  const allowCustom = args.allow_custom !== false
  const placeholder = String(args.placeholder || (options.length ? '或输入自定义回复…' : '输入你的回复…'))
  const draftKey = `${current.id || ''}:${row.id}`
  const savedDraft = askDrafts.get(draftKey) || { picked: [], custom: '' }

  const card = el('section', 'hitlCard askCard')
  card.dataset.kind = 'ask_user'
  card.dataset.risk = 'input'

  const head = el('div', 'hitlHead askHead')
  const titleWrap = el('div', 'hitlTitle askTitle')
  titleWrap.append(icon('chat'), el('strong', '', question))
  head.append(titleWrap)
  if (totalPending > 1) head.append(el('span', 'hitlQueue', `1 / ${totalPending}`))
  const dismissBtn = button('', () => {
    if (row.pending) return
    askDrafts.delete(draftKey)
    leavingAskKey = row.approvalId || row.id
    animateAskCardOut(card, dock, () => {
      leavingAskKey = ''
      decide(row, 'reject', { reason: '用户跳过了该提问' })
    })
  }, 'icon askDismiss', 'x')
  dismissBtn.ariaLabel = dismissBtn.title = '跳过此提问 (Esc)'
  head.append(dismissBtn)
  card.append(head)

  if (detail) card.append(el('p', 'askDetail', detail))

  const submitAnswer = (answerText, selectedList = [], chosenBtn = null) => {
    const clean = String(answerText || '').trim()
    if (!clean || row.pending) return
    askDrafts.delete(draftKey)
    if (chosenBtn) chosenBtn.classList.add('chosen')
    card.querySelectorAll('button, input').forEach(n => { n.disabled = true })
    leavingAskKey = row.approvalId || row.id
    const updatedArgs = { ...args, _answer: clean, _selected: selectedList.length ? selectedList : [clean] }
    const delay = chosenBtn && !matchMedia('(prefers-reduced-motion: reduce)').matches ? 110 : 0
    setTimeout(() => {
      animateAskCardOut(card, dock, () => {
        leavingAskKey = ''
        decide(row, 'approve', { updatedArgs })
      })
    }, delay)
  }

  const picked = new Set(Array.isArray(savedDraft.picked) ? savedDraft.picked.filter(o => options.includes(o)) : [])
  const saveDraft = customVal => {
    askDrafts.set(draftKey, { picked: [...picked], custom: customVal })
  }

  if (options.length) {
    const optWrap = el('div', 'askOptions')
    let confirmMultiBtn = null
    options.forEach((rawOpt, idx) => {
      const parsed = parseAskOption(rawOpt)
      const btn = el('button', 'askOption' + (parsed.recommended ? ' recommended' : ''))
      btn.type = 'button'
      btn.disabled = Boolean(row.pending)
      btn.dataset.index = String(idx + 1)
      btn.append(el('span', 'askOptKey', String(idx + 1)), el('span', 'askOptText', parsed.label))
      if (parsed.recommended) btn.append(el('span', 'askRecBadge', '推荐'))
      btn.append(icon('check'))
      if (picked.has(rawOpt)) {
        btn.classList.add('chosen')
        btn.setAttribute('aria-pressed', 'true')
      }
      btn.onclick = () => {
        if (!multi) {
          submitAnswer(parsed.label, [parsed.label], btn)
          return
        }
        if (picked.has(rawOpt)) picked.delete(rawOpt)
        else picked.add(rawOpt)
        btn.classList.toggle('chosen', picked.has(rawOpt))
        btn.setAttribute('aria-pressed', String(picked.has(rawOpt)))
        if (confirmMultiBtn) confirmMultiBtn.disabled = picked.size === 0
        saveDraft(card.querySelector('.askInput')?.value || '')
      }
      optWrap.append(btn)
    })
    card.append(optWrap)
    if (multi) {
      const rowActions = el('div', 'askMultiActions')
      confirmMultiBtn = button('确认选择', () => {
        const list = [...picked].map(o => parseAskOption(o).label)
        if (list.length) submitAnswer(list.join('、'), list)
      }, 'hitlBtn approve btnPrimary')
      confirmMultiBtn.disabled = picked.size === 0
      rowActions.append(confirmMultiBtn)
      card.append(rowActions)
    }
  }

  if (allowCustom || !options.length) {
    const form = el('form', 'askInputRow')
    const field = el('input', 'askInput')
    field.type = 'text'
    field.placeholder = placeholder
    field.ariaLabel = question
    field.value = savedDraft.custom || ''
    field.disabled = Boolean(row.pending)
    const sendBtn = button('回复', null, 'hitlBtn approve btnPrimary askSendBtn')
    sendBtn.type = 'submit'
    sendBtn.disabled = !field.value.trim() || Boolean(row.pending)
    field.oninput = () => {
      sendBtn.disabled = !field.value.trim() || Boolean(row.pending)
      saveDraft(field.value)
    }
    form.onsubmit = e => {
      e.preventDefault()
      if (field.value.trim()) submitAnswer(field.value.trim(), [])
    }
    form.append(field, sendBtn)
    card.append(form)
    if (!options.length) queueMicrotask(() => field.focus())
  }

  return card
}

function renderHitlDock() {
  const dock = $('#hitlDock')
  if (!dock) return
  const { chat, busy, demo } = current
  const pendingApprovals = chat.rows.filter(r => r.kind === 'tool' && r.state === 'approval')
  if (pendingApprovals.length) {
    const row = pendingApprovals[0]
    if (leavingAskKey && (row.approvalId === leavingAskKey || row.id === leavingAskKey)) return
    const key = ['approval', row.id, row.name, row.approvalId || '', row.pending ? 1 : 0, row.risk || '', row.scopeKey || '', pendingApprovals.length, demo ? 1 : 0].join('|')
    if (lastHitlKey === key && !dock.hidden) return
    lastHitlKey = key

    if (row.name === 'ask_user') {
      dock.replaceChildren(buildAskUserCard(row, pendingApprovals.length, dock))
      dock.hidden = false
      return
    }

    const renderer = toolRenderer(row.name)
    const risk = row.risk || 'medium'
    const card = el('section', 'hitlCard')
    card.dataset.kind = 'approval'
    card.dataset.risk = risk

    const target = shortTargetName(row)
    const head = el('div', 'hitlHead')
    const titleWrap = el('div', 'hitlTitle')
    const displayLabel = row.connectorName ? `${row.connectorName} · ${renderer.label || row.name}` : (renderer.label || row.name)
    titleWrap.append(
      icon('shield'),
      el('strong', '', displayLabel),
      target ? el('span', 'hitlTarget', target) : '',
    )
    if (risk === 'high') {
      titleWrap.append(el('span', 'hitlBadge high', '高风险'))
    }
    head.append(titleWrap)
    if (pendingApprovals.length > 1) {
      head.append(el('span', 'hitlQueue', `1 / ${pendingApprovals.length}`))
    }

    const details = el('details', 'hitlDetails')
    const detailsToggle = el('summary', 'hitlDetailsToggle', '查看详情')
    details.append(detailsToggle)
    details.ontoggle = () => {
      if (details.open && details.childElementCount === 1) {
        details.append(buildHitlDetails(row))
      }
    }

    const actions = el('div', 'hitlActions')
    const canAllowSession = !demo && Boolean(row.scopeKey) && risk !== 'high'
    const btns = el('div', 'hitlBtns')
    const rejectBtn = button('拒绝', () => decide(row, 'reject'), 'hitlBtn reject')
    rejectBtn.disabled = Boolean(row.pending)
    btns.append(rejectBtn)
    if (canAllowSession) {
      const sessionBtn = button('本会话允许同类', () => decide(row, 'allow_session'), 'hitlBtn allowSession')
      sessionBtn.disabled = Boolean(row.pending)
      btns.append(sessionBtn)
    }
    const approveBtn = button(row.pending ? '提交中…' : '允许本次', () => decide(row, 'approve'), 'hitlBtn approve btnPrimary')
    approveBtn.disabled = Boolean(row.pending)
    btns.append(approveBtn)
    actions.append(details, btns)

    if (row.reason) {
      card.append(head, el('p', 'hitlReason', row.reason), actions)
    } else {
      card.append(head, actions)
    }
    dock.replaceChildren(card)
    dock.hidden = false
    return
  }

  if (!busy && !demo && canReconcile(chat.run)) {
    const ids = chat.run.needsReview || []
    const key = ['reconcile', current.id || '', ids.join(',')].join('|')
    if (lastHitlKey === key && !dock.hidden) return
    lastHitlKey = key

    const card = el('section', 'hitlCard')
    card.dataset.kind = 'reconcile'
    card.dataset.risk = 'high'
    const head = el('div', 'hitlHead')
    const titleWrap = el('div', 'hitlTitle')
    titleWrap.append(icon('shield'), el('strong', '', '需要核实外部副作用'), el('span', 'hitlBadge high', `${ids.length} 项待核实`))
    head.append(titleWrap)
    const actions = el('div', 'hitlActions')
    actions.append(el('span', 'hitlText', '请先核实中断前工具的执行状态后再继续。'))
    const btns = el('div', 'hitlBtns')
    btns.append(button('核实并继续', () => reconcileForm(current), 'hitlBtn approve btnPrimary'))
    actions.append(btns)
    card.append(head, actions)
    dock.replaceChildren(card)
    dock.hidden = false
    return
  }

  if (lastHitlKey !== '') {
    lastHitlKey = ''
    dock.hidden = true
    dock.replaceChildren()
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
  const sig = siblings.map(c => [c.id,c.status,c.step,c.title].join(':')).join('|')
  if (sig !== strip.dataset.sig) {
    strip.dataset.sig = sig
    strip.replaceChildren(...siblings.map(c => {
      const b = button('', () => openSession(c.sessionId), 'taskChip')
      b.append(el('span','',c.title), el('small','', taskLabels[c.status] + (c.step ? ' · 第 ' + c.step + ' 步' : '')))
      return b
    }))
  }
}
$('#clearScope').onclick = () => { if (mainChat()) selectedTopic = null; start() }
$('#showBrief').onclick = () => workspace.showBrief(focusedTask())

function paint() {
  const { chat, busy, loading, demo, stopping } = current
  const { rows, run } = chat
  const merged = feed.merge(mainChat() ? rows : [], board?.tasks || [], pending)
  const visible = mainChat() ? merged : rows
  render.sync(current, pinned, visible)
  taskContext()
  showRecovery(chat)
  renderHitlDock()
  const task = focusedTask()
  const blank = !busy && !loading && !visible.length && !chat.error && !run
  const isEmpty = blank && !task
  $('#taskStart').hidden = !blank || !task
  $('#taskStart h2').textContent = task?.title || ''
  $('#demo').disabled = creating
  $('main')?.classList.toggle('is-empty', isEmpty)
  $('#welcome').hidden = !isEmpty
  $('#welcomeSuggestions').hidden = !isEmpty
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
  const cleanError = formatError(chat.error)
  $('#notice div').textContent = review ? reason : partial
    ? '中断前的回答已单独保留。继续时会使用原输入重新生成这一步。' + (cleanError ? ' ' + cleanError : '')
    : (cleanError || reason)
  $('#resume').hidden = demo || !canResume(run)
  $('#resume').lastChild.textContent = truncated ? '继续生成' : partial ? '重新生成这一步'
    : run?.endReason === 'budget_exhausted' ? '追加预算并继续' : '从断点继续'
  $('#reconcile').hidden = demo || !canReconcile(run)
  $('#regenerate').hidden = demo || !truncated || !canResume(run)
  controls()
  syncWave()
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
  current?.decision?.('reject')
  waitingSince = null
  if (current && !current.id && !current.demo && !creating && (s.id || s.demo)) {
    drafts.set(null, input.value)
  }
  if (current?.id) {
    if (input.value) drafts.set(draftKey, input.value)
    else drafts.delete(draftKey)
  }
  closePopovers()
  if (dialog.open) dialog.close()
  if (smallScreen.matches) sidebar(false)
  current = s
  lastHitlKey = ''
  $('h1').textContent = s.title
  document.title = s.title + ' · ' + ($('#portraitName')?.textContent || 'XGbot')
  $('#create').hidden = $('#sample').hidden = !s.demo
  $('#welcome time').textContent = new Date().toLocaleTimeString('zh-CN', { hour: '2-digit', minute: '2-digit' })
  showTools(false)
  draftKey = draftFor(s.id)
  input.value = s.demo ? '' : drafts.get(draftKey) || ''
  if (!s.id && !s.demo) drafts.delete(null)
  input.oninput()
  sessionList($('#sessions'))
  paint()
  bottom()
  history.replaceState(null, '', s.demo ? '#demo' : s.id ? '#session/' + encodeURIComponent(s.id) : location.pathname)
}

async function sync(s) {
  clearTimeout(s.poll)
  try {
    const revision = s.uiStore.revision
    const data = await request(path(s))
    if (s !== current && pending.get(s.id) !== s) return
    const availabilityChanged = Boolean(s.preferencesWarning) !== Boolean(data.uiStateUnavailable)
    s.chat = Conversation.restore(data, availabilityChanged ? null : s.chat)
    if (data.uiStateUnavailable && !s.preferencesWarning) {
      toast('界面偏好暂不可用，已保留原文件。本次调整仅在页面内生效。')
    }
    s.preferencesWarning = Boolean(data.uiStateUnavailable)
    if (data.enableUi && !data.uiStateUnavailable) {
      if (s.uiStore.sessionId === s.id) s.uiStore.sync(data.uiState || {}, revision)
      else s.uiStore = createUiStore(s.id, data.uiState || {})
    } else if (data.enableUi && data.uiStateUnavailable && s.uiStore.sessionId) {
      s.uiStore.dispose?.()
      s.uiStore = new UIStateStore()
    }
    s.enableUi = Boolean(data.enableUi)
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
$('#newChat').onclick = $('#new').onclick = $('#create').onclick = start
$('#demo').onclick = play

function receive(s, type, data) {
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

$('#replay').onclick = () => {
  if (!current.busy) return play()
  current.decision?.('reject')
  current.busy = false
  current.chat.finish(null)
  paint()
}

async function decide(row, decision, opts = null) {
  const s = current
  if (s.demo) return s.decision?.(decision === 'allow_session' ? 'approve' : decision)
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

// A session can keep running while another tab in the sidebar is selected.
// Reconnect by reading state, never by resending a prompt or an approval.
async function run(s, message, action, extension, resolutions) {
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
      ? await request(path(s) + '/prompt', { message, topicId, budget: absoluteBudget(s.budget) }, crypto.randomUUID())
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
    toast(e.message)
    await sync(s)
    if (current === s) {
      if (message && !input.value && !s.busy && s.chat.run?.turn === turn) {
        input.value = message
        input.oninput()
      }
    }
  } finally {
    s.busy = !s.chat.ended && !s.unavailable
    if (!s.busy) {
      feed.finish(s)
      pending.delete(s.id)
    }
    s.stopping = false
    if (current === s) {
      paint()
    }
    refresh(s.id === board?.chatSessionId)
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

function showBtwDock(resp) {
  const dock = $('#btwDock')
  if (!dock) return
  const head = el('div', 'btwHead')
  const tags = el('div', 'taskBunnyRow')
  tags.style.margin = '0'
  if (health.admin_mode) {
    tags.append(el('span', 'bunnyBadge isa', '/btw 零污染侧通道'))
    if (resp.rare_word_hits?.length) tags.append(el('span', 'bunnyBadge attn-L1', `命中 ${resp.rare_word_hits.length} 条稀缺词`))
  } else {
    tags.append(el('span', 'bunnyBadge isa', '顺便回答 · 未打断当前任务'))
  }
  const close = button('', () => { dock.hidden = true; dock.replaceChildren() }, 'icon')
  close.ariaLabel = '关闭顺便回答'
  close.append(icon('x'))
  head.append(tags, close)
  const body = el('p', 'btwBody', resp.answer || '')
  dock.replaceChildren(head, body)
  dock.hidden = false
}

let bunnyEventSource = null
function connectBunnySSE() {
  if (bunnyEventSource || typeof EventSource === 'undefined') return
  try {
    bunnyEventSource = new EventSource('/bunny/events')
    bunnyEventSource.addEventListener('overview', e => {
      try { workspace.syncBunny(JSON.parse(e.data)) } catch { /* ignore */ }
    })
    for (const evType of ['assignment_updated', 'outbox_pushed', 'brief_updated', 'ledger_updated', 'compaction_triggered']) {
      bunnyEventSource.addEventListener(evType, () => {
        workspace.reloadBunny()
        if (evType === 'assignment_updated' && board) refresh(false)
      })
    }
    bunnyEventSource.onerror = () => { /* EventSource auto-reconnects silently */ }
  } catch { /* ignore in non-browser environments */ }
}

$('#composer').onsubmit = async e => {
  e.preventDefault()
  if (send.disabled) return
  let s = current
  const message = input.value.trim()
  if (s.busy && !s.demo && !message) return stop(s)
  if (s.chat.run?.endReason === 'loop_guard') return $('#resume').click()
  if (!message) return

  // Invisible Harness side-lane auto-triage: quick conversational side-questions (or busy-state lookups)
  // are answered transparently on Bunny's zero-pollution side-lane without forcing users to learn /btw.
  const looksSideQuestion = s.busy || /^(?:\/btw(?:\s|$)|顺便问|顺便查|顺便看|对了[，,]?\s*(?:问|之前)|btw\s)/i.test(message)
  if (looksSideQuestion) {
    try {
      const tri = await request('/bunny/triage', { space_id: 'default', message, session_busy: Boolean(s.busy) })
      if (tri?.route === 'side_lane') {
        input.value = ''
        input.oninput()
        showBtwDock(tri)
        workspace.reloadBunny()
        return
      }
    } catch { /* fall through to normal main loop */ }
  }
  if (s.busy && !s.demo) return stop(s)

  if (!s.id) {
    creating = true
    input.readOnly = true
    controls()
    try {
      const name = [...message.split('\n')[0]].slice(0, 32).join('')
      const enableUi = enableUiPref
      const enableWebTools = webMode === 'on' && health.web_tools_ready !== false
      const data = await request('/sessions', { name, thinkingLevel: level, permissionMode, enableUi, enableWebTools })
      if (current !== s) return refresh()
      s = {
        ...newChat(data.enableUi ? data.id : null),
        budget: s.budget,
        id: data.id,
        title: name,
        model: data.model,
        level: data.thinkingLevel,
        permissionMode: data.permissionMode || permissionMode,
        confirm: data.confirm_tools || [],
        enableUi: Boolean(data.enableUi),
        enableWebTools: Boolean(data.enableWebTools),
      }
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
  current.loading = true
  controls()
  try {
    const [h, prov] = await Promise.all([request('/health'), request('/providers').catch(() => null)])
    health = h
    if (prov) providerState = prov
    if (!health.admin_mode && permissionMode === 'yolo') {
      permissionMode = 'default'
    }
    workspace.syncAdminMode(Boolean(health.admin_mode))
    workspace.reloadConnectorsAndRules()
    if (health.admin_mode) {
      tools = await request('/tools').catch(() => [])
    } else {
      tools = []
    }
    level = health.thinking_level
    webMode = health.web_tools_ready === false ? 'off' : 'on'
    workspace.connection(true)
    controls()
    await refresh(true)
    connectBunnySSE()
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
  if (h === '#demo') {
    if (!current?.demo) play()
  } else if (h.startsWith('#session/')) {
    const id = decodeURIComponent(h.slice(9))
    if (id && current?.id !== id) openSession(id)
  } else if (!h) start()
}
window.addEventListener('hashchange', navigateHash)
const route = location.hash
await init()
if (route === '#demo') play()
else if (route.startsWith('#session/')) openSession(decodeURIComponent(route.slice(9)))
else start()
