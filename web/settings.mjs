import { $, button, el, erase, icon, keyedList, reveal } from './dom.mjs'
import { dismissToast, toast } from './view.mjs'

export const normalizePermMode = id => id === 'strict' ? 'strict' : 'default'

function toggle(label, checked, change) {
  const btn = button('', async () => {
    if (btn.ariaBusy === 'true') return
    btn.ariaBusy = 'true'
    try {
      await change(!checked)
      checked = !checked
      btn.setAttribute('aria-checked', String(checked))
    } catch (err) { toast(err.message) }
    finally { btn.ariaBusy = 'false' }
  }, 'buiSwitch')
  btn.type = 'button'
  btn.setAttribute('role', 'switch')
  btn.setAttribute('aria-checked', String(checked))
  btn.ariaLabel = label
  const thumb = el('span', 'buiSwitchThumb')
  thumb.append(el('i'))
  btn.append(thumb)
  return btn
}

function row(label, hint, control) {
  const wrap = el('div', 'settingsRow')
  const copy = el('div', 'settingsRowCopy')
  copy.append(el('strong', '', label))
  if (hint) copy.append(el('small', '', hint))
  wrap.append(copy, control)
  return wrap
}

function disclosure(title, glyph, cls) {
  const wrap = el('details', cls)
  const summary = el('summary', 'settingsLink')
  summary.append(icon(glyph), el('span', '', title), icon('chevron'))
  wrap.append(summary)
  return wrap
}

function policyList(mode, change) {
  const list = el('div', 'policyList')
  const error = el('small', 'policyError')
  error.setAttribute('role', 'alert')
  async function pick(id) {
    if (id === mode || list.ariaBusy === 'true') return
    list.ariaBusy = 'true'
    error.textContent = ''
    try {
      mode = await change(id)
      for (const b of list.querySelectorAll('button')) b.ariaPressed = String(b.dataset.mode === mode)
    } catch (err) { error.textContent = err.message }
    finally { list.ariaBusy = 'false' }
  }
  for (const [id, label, hint] of [
    ['default', '重要操作前询问', '日常操作直接进行，遇到风险时先问我。'],
    ['strict', '修改前都询问', '修改文件或运行命令前先问我。已在本次对话允许的操作除外。'],
  ]) {
    const b = button('', () => pick(id), 'policyOption')
    b.dataset.mode = id
    b.ariaPressed = String(id === mode)
    const copy = el('span', 'policyCopy')
    copy.append(el('strong', '', label), el('small', '', hint))
    b.append(copy, icon('check'))
    list.append(b)
  }
  list.append(error)
  return list
}

function ruleSettings(request) {
  const group = disclosure('我的规则', 'list', 'ruleSettings')
  const form = el('form', 'ruleForm')
  const select = el('select')
  select.id = 'customRuleAction'
  select.ariaLabel = '处理方式'
  select.add(new Option('先问我', 'ask_first'))
  select.add(new Option('自动允许', 'allow'))
  const input = el('input')
  input.id = 'customRuleInput'
  input.ariaLabel = '规则内容'
  input.placeholder = '例如，修改文件'
  input.required = true
  const add = button('添加', null, 'secondaryBtn')
  add.id = 'addCustomRule'
  add.type = 'submit'
  add.disabled = true
  input.oninput = () => { add.disabled = !input.value.trim() }
  form.append(select, input, add)
  const list = el('div', 'ruleList')
  group.append(el('p', 'settingsDesc', '按操作名称或关键词匹配。规则冲突时会先问你。'), form, list)
  let revision = 0
  function show({ rules }) {
    revision++
    list.replaceChildren()
    for (const r of rules || []) {
      const item = el('div', 'ruleItem')
      const del = button('删除', async () => {
        del.disabled = true
        del.ariaBusy = 'true'
        try {
          await request('/rules/' + encodeURIComponent(r.id), undefined, undefined, 'DELETE')
          await erase(item)
          toast('规则已删除')
        } catch (err) { del.disabled = false; del.ariaBusy = 'false'; toast(err.message) }
      }, 'ruleDelBtn')
      item.append(el('small', '', r.action === 'ask_first' ? '先问我' : '自动允许'), el('span', '', r.text), del)
      list.append(item)
    }
  }
  group.ontoggle = async () => {
    if (!group.open || revision) return
    try {
      const result = await request('/rules')
      if (!revision) show(result)
    } catch (err) { toast(err.message) }
  }
  form.onsubmit = async e => {
    e.preventDefault()
    const text = input.value.trim()
    if (!text || add.disabled) return
    add.disabled = input.disabled = true
    try {
      show(await request('/rules', { action: select.value, text }))
      input.value = ''
    } catch (err) { toast(err.message) }
    finally { input.disabled = false; input.oninput() }
  }
  return group
}

async function terminalSetting(container, request) {
  // A connector grant alone cannot give a read-only server a shell.
  try {
    const tools = await request('/tools')
    if (!tools.some(t => ['bash', 'shell', 'zsh', 'powershell'].includes(t.name))) return
    const { connectors } = await request('/connectors')
    const terminal = connectors.find(c => c.id === 'builtin_terminal')
    if (!terminal) return
    const label = '允许在本机运行命令'
    const control = toggle(label, terminal.enabled, async enabled => {
      const saved = await request('/connectors/builtin_terminal', { enabled }, undefined, 'PUT')
      if (saved.connectors.find(c => c.id === terminal.id)?.enabled !== enabled) throw Error('权限未更新，请重试')
    })
    control.dataset.connector = terminal.id
    container.prepend(row(label, '命令可能修改文件。高风险操作仍会先问你。', control))
  } catch (err) { container.prepend(el('p', 'policyError', '无法读取本机权限。' + err.message)) }
}

export function createSettingsModal({ dialog, request, workspace, getState, onPermissionChange, onChartsChange }) {
  return function openSettings(initial = 'general') {
    dismissToast()
    const content = el('div', 'settingsContent')
    const back = $('#settingsBack')
    const titles = { general: '设置', permissions: '操作权限', memory: '记忆' }
    function show(page) {
      const st = getState()
      const previous = content.dataset.page
      content.dataset.page = page
      content.scrollTop = 0
      content.replaceChildren()
      $('#dialogTitle').textContent = titles[page]
      back.hidden = page === 'general'
      if (page === 'general') {
        const links = el('div', 'settingsGroup')
        function link(id, glyph) {
          const b = button('', () => show(id), 'settingsLink', glyph)
          b.dataset.page = id
          b.append(el('span', '', titles[id]), icon('chevron'))
          links.append(b)
        }
        if (st.health.memory_enabled !== false) link('memory', 'memory')
        link('permissions', 'shield')
        content.append(workspace.appearance(), links)
      } else if (page === 'permissions') {
        const policy = normalizePermMode(st.current?.permissionMode || st.permissionMode)
        const extras = el('div', 'settingsGroup')
        const charts = '自定义图表'
        extras.append(row(charts, '允许回答在隔离、断网的环境中运行图表脚本。',
          toggle(charts, st.advancedUiPref, onChartsChange)), ruleSettings(request))
        content.append(el('h3', '', '什么时候需要我确认？'), policyList(policy, onPermissionChange), extras)
        terminalSetting(extras, request)
      } else if (page === 'memory') {
        memoryPage(content, request)
      }
      if (previous) {
        const returning = page === 'general'
        const target = returning ? content.querySelector('[data-page="' + previous + '"]') : back
        target?.focus({ preventScroll: true })
        reveal(content, 'perspective(800px) translateX(' + (returning ? '-14px' : '14px') + ') rotateY(3deg)')
      }
    }
    back.onclick = () => show('general')
    dialog.classList.add('settingsModal')
    $('#dialogBody').replaceChildren(content)
    show(initial)
    if (!dialog.open) dialog.showModal()
  }
}

function memoryPage(content, request) {
  const quick = el('form', 'memoryQuickAdd')
  const input = el('input')
  input.maxLength = 300
  input.ariaLabel = input.placeholder = '想让我记住什么？'
  const save = button('记住', null, 'btnPrimary')
  save.type = 'submit'
  save.disabled = true
  input.oninput = () => { save.disabled = !input.value.trim() }
  quick.append(icon('bookmark'), input, save)

  const toolbar = el('div', 'memoryToolbar')
  const searchBox = el('label', 'memorySearchBox')
  const search = el('input', 'memorySearch')
  search.type = 'search'
  search.ariaLabel = search.placeholder = '搜索记忆'
  searchBox.append(icon('search'), search)
  const organize = button('整理', async () => {
    organize.disabled = true
    organize.replaceChildren(icon('refresh'), '整理中')
    const before = revision
    try {
      await refresh(await request('/memories/consolidate', {}, undefined, 'POST'), before)
      toast('记忆已整理')
    } catch (err) { toast(err.message) }
    finally { organize.disabled = false; organize.replaceChildren(icon('refresh'), '整理') }
  }, 'memoryCleanBtn', 'refresh')
  organize.dataset.action = 'consolidate-memory'
  toolbar.append(searchBox, organize)
  toolbar.hidden = true
  const list = el('div', 'memoryUnifiedList')
  content.append(el('p', 'settingsDesc', '我会从对话中记下你的偏好和重要的事。你也可以直接告诉我。'), quick, toolbar, list)

  function note(entry, pending) {
    const item = el('div', 'memoryItem ' + (pending ? 'pending' : 'topic'))
    if (pending) item.dataset.inboxId = entry.id
    else item.dataset.slug = entry.slug
    const head = el('div', 'memoryItemHead')
    const label = entry.action === 'forget' ? '待忘记' : entry.action === 'correct' ? '待更新' : '刚记下'
    const title = pending ? entry.topicHint || label : entry.title
    const date = entry.createdAt || entry.updatedAt
    head.append(el('strong', '', title))
    if (date) head.append(el('time', '', new Date(date).toLocaleDateString('zh-CN', { month: 'short', day: 'numeric' })))
    const forget = button('忘掉', async () => {
      forget.disabled = true
      forget.ariaBusy = 'true'
      const path = pending ? 'inbox/' + encodeURIComponent(entry.id) : 'topics/' + encodeURIComponent(entry.slug)
      const before = revision
      try {
        const data = await request('/memories/' + path, undefined, undefined, 'DELETE')
        await refresh(data, before, item)
        toast(data.deleted ? '已忘掉这条记忆' : '这条记忆已不在列表中')
      } catch (err) { forget.disabled = false; forget.ariaBusy = 'false'; toast(err.message) }
    }, 'memoryForgetBtn')
    head.append(forget)
    item.append(head)
    const text = pending ? entry.statement : entry.summary
    if (text) item.append(el('p', 'memoryItemText', text))
    if (!pending && entry.content?.trim() && entry.content.trim() !== text) {
      const detail = el('details', 'memoryDetail')
      detail.append(el('summary', '', '查看全文'), el('div', 'memoryDetailBody', entry.content))
      item.append(detail)
    }
    return item
  }

  const draw = keyedList(list)
  function render(data) {
    const topics = data.topics || [], inbox = data.inbox || []
    const query = search.value.trim()
    const empty = !(topics.length || inbox.length)
    toolbar.hidden = empty && !query
    draw(place => {
      if (empty) place('empty', [!!query], () => {
        const blank = el('div', 'memoryEmpty')
        blank.append(icon(query ? 'search' : 'memory'), el('strong', '', query ? '没有找到相关记忆' : '还没有记忆'),
          el('span', '', query ? '换个关键词试试' : '比如，告诉我你喜欢怎样安排周末。'))
        return blank
      })
      for (const o of inbox) place('inbox/' + o.id, [o.action, o.topicHint, o.statement, o.createdAt], () => note(o, true))
      for (const t of topics) place('topics/' + t.slug, [t.title, t.summary, t.content, t.updatedAt], () => note(t, false))
    })
  }

  // Ignore a slow search after another query or a write has superseded it.
  let timer, revision = 0
  async function load() {
    if (!list.isConnected) return
    const current = ++revision
    try {
      const result = await request('/memories/overview?q=' + encodeURIComponent(search.value.trim()))
      if (current === revision) render(result)
    } catch (err) {
      if (current === revision) list.replaceChildren(el('p', 'policyError', err.message), button('重试', load, 'secondaryBtn'))
    }
  }
  async function refresh(data, before, item) {
    clearTimeout(timer)
    // Overlapping writes can return snapshots out of order. Only a new read
    // can settle their combined result, even when the search box is empty.
    const stale = before !== revision
    const current = ++revision
    if (item && data.deleted) await erase(item)
    if (current !== revision || !list.isConnected) return
    if (stale || search.value.trim()) return load()
    render(data)
  }
  quick.onsubmit = async e => {
    e.preventDefault()
    const statement = input.value.trim()
    if (!statement || save.disabled) return
    input.readOnly = save.disabled = true
    const before = revision
    try {
      const data = await request('/memories/inbox', { statement, action: 'remember' }, undefined, 'POST')
      input.value = ''
      if (before === revision) search.value = ''
      await refresh(data, before)
      toast('记住了')
    } catch (err) { toast(err.message) }
    finally { input.readOnly = false; input.oninput() }
  }
  search.oninput = () => {
    revision++
    clearTimeout(timer)
    timer = setTimeout(load, 180)
  }
  list.append(el('p', 'empty', '正在读取记忆…'))
  load()
}
