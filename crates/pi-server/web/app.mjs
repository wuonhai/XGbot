import { Conversation, buildResolutions, canReconcile, canResume, readEvents, userText, active } from './events.mjs'
import { $, el, button, icon } from './dom.mjs'
import { toast, dismissToast, formatError, transcript, showTrace, showRecovery, usageLabel, guardLabel } from './view.mjs'
import { title, playback, demoTurns } from './demo.mjs'
import { createDefaultRegistry } from './ui/registry.mjs'
import { createSyncedStore, UIStateStore } from './ui/state.mjs'

const input = $('#prompt'), send = $('#send'), scroll = $('#scroll'), dialog = $('dialog')
const uiRegistry = createDefaultRegistry()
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
const render = transcript($('#messages'), scroll, decide, { registry: uiRegistry, onDraft: fillDraftFromUi })
const smallScreen = matchMedia('(max-width: 760px)')
const pending = new Map()
const drafts = new Map()
let sessions = [], tools = [], health = {}, providerState = null, level, webMode = 'on'
let policy = (() => {
  try {
    const saved = localStorage.getItem('xgbot.approvalPolicy')
    return saved === 'all' ? 'all' : 'write'
  } catch { return 'write' }
})()
let current, trace = false, pinned = true, creating = false
let frame, poll, traceTimer, waitingSince, traceRequest = 0
const levels = { off: '关闭', minimal: '最低', low: '低', medium: '中', high: '高', xhigh: '极高', max: '最大' }
const policies = { write: '写入前确认（推荐）', all: '每次工具调用均确认' }
const defaults = ['write', 'edit', 'bash', 'zsh', 'powershell', 'shell', 'tool_hub']
function confirmation() {
  const required = tools.filter(t => policy === 'all' || t.requires_confirmation).map(t => t.name)
  return [...new Set([...defaults, ...required])]
}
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
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'k' && !dialog.open) {
    e.preventDefault()
    $('#search').click()
  }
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
  if (health.memory_enabled === false) {
    modal('长期记忆', el('p', 'empty', '当前未启用长期记忆（启动 pi-server 时附加 --memory 开启）'))
    return
  }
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

function keyBadgeText(p) {
  if (p.keyMode === 'env') {
    return `环境变量 ${p.envKey || ''} · ${p.keyConfigured ? '已生效' : '未设置'}`
  }
  if (p.keyMode === 'literal') {
    return `密钥字符串 ${p.keyPreview || '••••'}`
  }
  return `默认环境变量 · ${p.keyConfigured ? '已生效' : '未设置'}`
}

function openProviderEditor(existing = null) {
  const form = el('form', 'providerForm')
  const makeField = (label, inputNode) => {
    const row = el('label', 'providerField')
    row.append(el('span', '', label), inputNode)
    form.append(row)
    return inputNode
  }

  const idInput = el('input')
  idInput.required = true
  idInput.placeholder = '例如 deepseek 或 relay_1'
  idInput.value = existing?.id || ''
  idInput.readOnly = Boolean(existing)
  makeField('配置标识', idInput)

  const nameInput = el('input')
  nameInput.placeholder = '例如 DeepSeek 官方 / 备用中转'
  nameInput.value = existing?.name || ''
  makeField('显示名称', nameInput)

  const provInput = el('input')
  provInput.required = true
  provInput.placeholder = 'deepseek / openai / anthropic'
  provInput.value = existing?.provider || 'deepseek'
  makeField('厂商 Provider', provInput)

  const apiSelect = el('select')
  for (const apiVal of ['anthropic-messages', 'openai-completions', 'openai-responses']) {
    const opt = el('option', '', apiVal)
    opt.value = apiVal
    apiSelect.append(opt)
  }
  apiSelect.value = existing?.api || 'anthropic-messages'
  makeField('协议 API', apiSelect)

  const urlInput = el('input')
  urlInput.required = true
  urlInput.placeholder = 'https://api.deepseek.com/anthropic'
  urlInput.value = existing?.baseUrl || 'https://api.deepseek.com/anthropic'
  makeField('Base URL', urlInput)

  const modelInput = el('input')
  modelInput.required = true
  modelInput.placeholder = 'deepseek-flash'
  modelInput.value = existing?.model || 'deepseek-flash'
  makeField('模型 ID', modelInput)

  const modeSelect = el('select')
  for (const [val, lbl] of [
    ['env', '系统环境变量（env_key）'],
    ['literal', '直接密钥字符串（仅写本地 config.toml，界面脱敏）'],
    ['none', '按厂商默认环境变量'],
  ]) {
    const opt = el('option', '', lbl)
    opt.value = val
    modeSelect.append(opt)
  }
  modeSelect.value = existing?.keyMode || 'env'
  makeField('密钥方式', modeSelect)

  const envInput = el('input')
  envInput.placeholder = '例如 DEEPSEEK_API_KEY'
  envInput.value = existing?.envKey || 'DEEPSEEK_API_KEY'
  const envRow = el('label', 'providerField')
  envRow.append(el('span', '', '环境变量名'), envInput)
  form.append(envRow)

  const keyInput = el('input')
  keyInput.type = 'password'
  keyInput.autocomplete = 'off'
  keyInput.placeholder = existing?.keyMode === 'literal'
    ? `已保存 ${existing.keyPreview || '••••'}，留空保持不变`
    : '输入 API Key（不会以明文回显）'
  const keyRow = el('label', 'providerField')
  keyRow.append(el('span', '', 'API Key'), keyInput)
  form.append(keyRow)

  const setActiveWrap = el('label', 'providerCheck')
  const setActiveBox = el('input')
  setActiveBox.type = 'checkbox'
  setActiveBox.checked = !existing || existing.active
  setActiveWrap.append(setActiveBox, el('span', '', '保存后立即设为当前默认配置'))
  form.append(setActiveWrap)

  const syncKeyFields = () => {
    const mode = modeSelect.value
    envRow.hidden = mode !== 'env'
    envInput.required = mode === 'env'
    keyRow.hidden = mode !== 'literal'
    keyInput.required = mode === 'literal' && existing?.keyMode !== 'literal'
  }
  modeSelect.onchange = syncKeyFields
  syncKeyFields()

  const actions = el('div', 'actions')
  actions.append(
    button('返回列表', () => openProviders()),
    el('button', 'primary', '保存到 config.toml'),
  )
  actions.lastChild.type = 'submit'
  form.append(actions)

  form.onsubmit = async e => {
    e.preventDefault()
    const id = idInput.value.trim()
    if (!id) return toast('请填写配置标识')
    try {
      const snap = await request('/providers/' + encodeURIComponent(id), {
        name: nameInput.value.trim() || null,
        provider: provInput.value.trim(),
        api: apiSelect.value,
        baseUrl: urlInput.value.trim(),
        model: modelInput.value.trim(),
        keyMode: modeSelect.value,
        envKey: modeSelect.value === 'env' ? envInput.value.trim() : null,
        apiKey: modeSelect.value === 'literal' && keyInput.value.trim() ? keyInput.value.trim() : null,
        contextWindow: existing?.contextWindow ?? null,
        maxTokens: existing?.maxTokens ?? null,
        setActive: setActiveBox.checked,
      }, undefined, 'PUT')
      syncProviderSnapshot(snap)
      toast('配置已写入 .xgbot/config.toml')
      openProviders()
    } catch (err) { toast(err.message) }
  }
  modal(existing ? `编辑配置 · ${existing.id}` : '新增模型与密钥配置', form)
}

async function openProviders() {
  const wrap = el('div', 'providerPanel')
  const bar = el('div', 'providerBar')
  const pathBadge = el('code', 'providerPath', '加载中…')
  const list = el('div', 'providerList')

  const renderList = snap => {
    syncProviderSnapshot(snap)
    pathBadge.textContent = snap.configPath || '内存模式（未指定 config.toml）'
    pathBadge.title = snap.configPath || ''
    list.replaceChildren()
    if (!snap.providers?.length) {
      const fallback = el('div', 'providerCard active')
      const head = el('div', 'providerHead')
      const title = el('div', 'providerTitle')
      title.append(el('strong', '', '当前默认配置'), el('span', 'tag', '运行中'))
      head.append(title)
      fallback.append(
        head,
        el('div', 'providerMeta', `${snap.activeModel} · ${snap.activeApi}`),
        el('div', 'providerUrl', snap.activeBaseUrl),
      )
      list.append(fallback, el('p', 'empty', '尚未在配置文件中添加命名配置，点击「新增配置」或手动编辑 .xgbot/config.toml。'))
      return
    }
    for (const p of snap.providers) {
      const card = el('div', 'providerCard' + (p.active ? ' active' : ''))
      const head = el('div', 'providerHead')
      const title = el('div', 'providerTitle')
      title.append(el('strong', '', p.name), el('code', '', p.id))
      if (p.active) title.append(el('span', 'tag', '当前启用'))
      head.append(title)
      const detail = el('div', 'providerMeta', `${p.model} · ${p.api}`)
      const endpoint = el('div', 'providerUrl', p.baseUrl)
      const keyState = el('div', 'providerKey ' + (p.keyConfigured ? 'ok' : 'warn'), keyBadgeText(p))
      const actions = el('div', 'actions')
      if (!p.active) {
        actions.append(button('切换使用', async () => {
          try {
            const next = await request('/providers/active', { id: p.id }, undefined, 'PUT')
            renderList(next)
            toast(`已切换至「${p.name}」`)
          } catch (err) { toast(err.message) }
        }, 'primary'))
      }
      actions.append(
        button('编辑', () => openProviderEditor(p)),
        button('删除', async () => {
          try {
            const next = await request('/providers/' + encodeURIComponent(p.id), undefined, undefined, 'DELETE')
            renderList(next)
            toast(`已删除配置「${p.name}」`)
          } catch (err) { toast(err.message) }
        }, 'danger'),
      )
      card.append(head, detail, endpoint, keyState, actions)
      list.append(card)
    }
  }

  bar.append(
    button('新增配置', () => openProviderEditor(null), 'primary'),
    button('重载文件', async () => {
      try {
        const next = await request('/providers/reload', undefined, undefined, 'POST')
        renderList(next)
        toast('已重新加载 .xgbot/config.toml')
      } catch (err) { toast(err.message) }
    }),
  )
  wrap.append(pathBadge, bar, list)
  modal('模型与密钥（.xgbot/config.toml）', wrap)
  try {
    renderList(await request('/providers'))
  } catch (err) {
    list.replaceChildren(el('p', 'empty', err.message))
  }
}
$('#providers').onclick = openProviders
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
$('#model').onclick = () => {
  const locked = Boolean(current.id) || creating
  if (locked || !providerState?.providers?.length) {
    const list = el('div')
    for (const [id, label] of Object.entries(levels)) {
      const b = button(label, () => { level = id; dialog.close(); controls() }, 'option')
      b.disabled = locked
      if (id === (current.level ?? level)) b.append(icon('check'))
      list.append(b)
    }
    if (locked) list.append(el('p', 'empty', '当前会话的模型与思考强度已固定，可在新会话中更改；若需换 Key，请点击下方按钮。'))
    list.append(button('管理模型与密钥（.xgbot/config.toml）…', () => openProviders(), 'option providerLink'))
    return modal((current.model || health.model) + ' · 模型与思考强度', list)
  }
  const wrap = el('div', 'modelPicker')
  wrap.append(el('div', 'pickerLabel', '快速切换模型与密钥配置'))
  for (const p of providerState.providers) {
    const b = button('', async () => {
      try {
        const snap = await request('/providers/active', { id: p.id }, undefined, 'PUT')
        syncProviderSnapshot(snap)
        dialog.close()
        toast(`已切换至「${p.name}」`)
      } catch (err) { toast(err.message) }
    }, 'option')
    const info = el('span', 'pickerItem')
    info.append(el('strong', '', p.name), el('small', '', `${p.model} · ${keyBadgeText(p)}`))
    b.append(info)
    if (p.active) b.append(icon('check'))
    wrap.append(b)
  }
  wrap.append(button('管理 .xgbot/config.toml 配置…', () => openProviders(), 'option providerLink'))
  wrap.append(el('div', 'pickerLabel', '思考强度'))
  for (const [id, label] of Object.entries(levels)) {
    const b = button(label, () => { level = id; dialog.close(); controls() }, 'option')
    if (id === (current.level ?? level)) b.append(icon('check'))
    wrap.append(b)
  }
  modal('模型、密钥与思考强度', wrap)
}
function openSettings() {
  const panel = el('div', 'settingsPanel')
  const approvalGroup = el('div', 'settingsGroup')
  approvalGroup.append(
    el('div', 'settingsTitle', '工具审批策略（新会话默认）'),
    el('p', 'settingsDesc', '控制新会话执行文件写入、命令运行等敏感工具前是否需要手动审批。'),
  )
  const renderPolicyOptions = () => {
    const list = el('div')
    for (const [id, label] of Object.entries(policies)) {
      const b = button(label, () => {
        policy = id
        try { localStorage.setItem('xgbot.approvalPolicy', id) } catch { /* ignore */ }
        openSettings()
        toast(`默认工具审批已设为「${label}」`)
      }, 'option')
      if (id === policy) b.append(icon('check'))
      list.append(b)
    }
    return list
  }
  approvalGroup.append(renderPolicyOptions())
  if (current?.id) {
    approvalGroup.append(el(
      'div',
      'settingsCurrent',
      '当前会话已固定的需审批工具：' + (current.confirm?.join('、') || '沿用服务端默认设置'),
    ))
  }
  panel.append(approvalGroup)

  const otherGroup = el('div', 'settingsGroup')
  otherGroup.append(
    el('div', 'settingsTitle', '模型与密钥配置'),
    button('管理 .xgbot/config.toml 模型与密钥…', () => openProviders(), 'option providerLink'),
  )
  panel.append(otherGroup)
  modal('设置', panel)
}
$('#settings').onclick = openSettings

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
    modal(
      '联网搜索暂未就绪',
      el('p', '', 'DeepSeek 联网搜索（web_search / web_fetch）需要有效的 DeepSeek API Key。请先在「模型与密钥」中配置并生效后再开启。'),
      button('打开模型与密钥（.xgbot/config.toml）…', () => openProviders(), 'option providerLink'),
    )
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
  const isBlocked = !stop && blocked(chat) && !correcting
  input.disabled = !!(loading || current.unavailable || creating || stopping || isBlocked)
  send.disabled = !!(loading || current.unavailable || creating || stopping || (!stop && (current.sending || !input.value.trim() || isBlocked)))
  $('#resume').disabled = !!current.sending
  input.placeholder = correcting ? '输入新指令，回车继续当前任务'
    : isBlocked ? (chat.run?.needsReview?.length ? '有工具结果待核实，请先点击上方「核实副作用并继续」'
      : chat.run?.status === 'incomplete' ? '回答已截断，请点击上方「继续生成」或「重新生成这一步」'
      : '当前任务已中断，请点击上方按钮继续或新建会话')
    : stop ? '补充指令，回车调整当前任务' : demo ? '发消息开始真实会话' : '发消息或描述任务'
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
    ? (webOn ? '当前会话已开启联网搜索（新会话可切换）' : '当前会话未开启联网搜索（新会话可切换）')
    : (health.web_tools_ready === false ? '未检测到可用的 DeepSeek Key，点击查看配置' : (webOn ? '点击关闭联网搜索' : '点击开启联网搜索'))
  $('#webMode span').textContent = !id && health.web_tools_ready === false ? '联网未就绪' : '联网搜索'
  showUiStatus()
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
    : retry ? retryLabel : '正在等待模型响应'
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
  dismissToast()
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
    const revision = s.uiStore.revision
    const data = await request(path(s))
    if (s !== current) return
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
      const enableUi = true
      const enableWebTools = webMode === 'on' && health.web_tools_ready !== false
      const data = await request('/sessions', { name, thinkingLevel: level, confirm_tools: confirm, enableUi, enableWebTools })
      if (current !== s) return refresh()
      s = {
        ...newChat(data.enableUi ? data.id : null),
        budget: s.budget,
        id: data.id,
        title: name,
        model: data.model,
        level: data.thinkingLevel,
        confirm,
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
  try {
    const server = await Promise.all([request('/health'), request('/tools'), request('/providers').catch(() => null)])
    health = server[0]
    tools = server[1]
    if (server[2]) providerState = server[2]
    level = health.thinking_level
    webMode = health.web_tools_ready === false ? 'off' : 'on'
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
