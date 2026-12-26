import { $, button, el, erase, icon, motionAllowed, reveal, dissolve, setText, toggleDrawer } from './dom.mjs'
import { markdown, toast } from './view.mjs'
import { taskLabels } from './timeline.mjs'
import { answeredQuestion } from './tools.mjs'

function load(key, fallback) {
  try { return JSON.parse(localStorage.getItem('xgbot.' + key)) ?? fallback }
  catch { return fallback }
}
function save(key, value) {
  try { localStorage.setItem('xgbot.' + key, JSON.stringify(value)) }
  catch { toast('浏览器未能保存设置，本次修改只在当前页面生效') }
}
function download(name, text) {
  const link = el('a')
  link.href = URL.createObjectURL(new Blob([text], { type: 'text/markdown;charset=utf-8' }))
  link.download = name.replace(/[\\/:*?"<>|]/g, '_').slice(0, 80) + '.md'
  link.click()
  setTimeout(() => URL.revokeObjectURL(link.href), 30000)
}
function field(id, label, value, type = 'text') {
  const input = el('input')
  input.type = type
  input.id = id
  input.value = value
  input.ariaLabel = label
  input.placeholder = label
  input.required = true
  return input
}
function action(id, title, fn, cls = 'btnPrimary') {
  const node = button(title, fn, cls)
  node.id = id
  return node
}
function item(glyph, title, subtitle, detail, onClick) {
  const node = onClick ? button('', onClick, 'taskItem') : el('div', 'taskItem')
  const label = el('span')
  label.append(el('b', '', title))
  if (subtitle) label.append(el('span', '', subtitle))
  if (detail) label.append(el('small', '', detail))
  node.append(icon(glyph), label)
  return node
}

const dateTime = date => new Date(date.getTime() - date.getTimezoneOffset() * 60000).toISOString().slice(0, 19)
const timeOf = ts => new Date(ts).toLocaleTimeString('zh-CN', { hour: '2-digit', minute: '2-digit' })

function schedules({ modal, state, request, refresh, go }) {
  const zoneName = Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC'
  function dailyTime(cron) {
    const match = cron?.match(/^(\d+) (\d+) \* \* \*$/)
    if (match) return match[2].padStart(2, '0') + ':' + match[1].padStart(2, '0')
  }
  let entries = [], timer
  function sync(jobs) {
    const tasks = state().board?.tasks || []
    const behind = jobs.some(j => j.lastTaskId && !entries.some(e => e.lastTaskId === j.lastTaskId) &&
      !tasks.some(t => t.id === j.lastTaskId))
    entries = jobs
    clearTimeout(timer)
    timer = undefined
    const due = jobs.filter(j => j.enabled).map(j => j.nextAt)
    if (due.length || behind) {
      const delay = due.length ? Math.min(...due) - Date.now() : 500
      let backoff = 2500
      async function poll() {
        const active = timer
        await refresh()
        if (timer !== active) return
        timer = setTimeout(poll, backoff)
        backoff = Math.min(60000, backoff * 2)
      }
      timer = setTimeout(poll, behind ? 500 : delay < 0 ? 2500 : Math.min(60000, delay + 1100))
    }
  }
  function option(id, label, values, selected) {
    const box = el('select')
    box.id = id
    box.ariaLabel = label
    for (const [v, text] of values) box.add(new Option(text, v))
    box.value = selected
    return box
  }
  function line(label, control) {
    const node = el('label')
    node.append(el('span', '', label), control)
    return node
  }
  const stamp = ms => new Date(ms).toLocaleString('zh-CN', { month: 'numeric', day: 'numeric', hour: '2-digit', minute: '2-digit' })
  function status(r) {
    const { board, cards } = state()
    const last = board?.tasks.find(t => t.id === r.lastTaskId)
    const current = last && (cards.get(last.id)?.status || last.status)
    if (r.pendingAt) return '正在派发'
    if (!r.enabled) return !r.nextAt ? (r.skippedAt > (r.lastAt || 0) ? '已跳过' : '已触发') : '已暂停'
    if (r.nextAt <= Date.now() && current && !['completed', 'aborted', 'history'].includes(current)) return '等待上一轮 · ' + taskLabels[current]
    return '下次 ' + stamp(r.nextAt)
  }
  function editor(job, row) {
    const { board } = state()
    const form = el('form', 'localForm scheduleForm')
    const title = field('reminderTitle', '任务名称', job?.title || '')
    title.placeholder = '例如，每周整理一次账单'
    title.maxLength = 200
    const prompt = el('textarea')
    prompt.id = 'schedulePrompt'
    prompt.ariaLabel = '执行指令'
    prompt.placeholder = '告诉助手要做什么，留空时使用任务名称'
    prompt.value = job?.prompt || ''
    const daily = dailyTime(job?.cron)
    const kind = option('scheduleKind', '频率', [['once', '仅一次'], ['daily', '每天'], ['cron', '自定义']],
      daily ? 'daily' : job?.cron ? 'cron' : 'once')
    const fallback = Date.now() + 3600000
    const when = field('reminderTime', '执行时间', dateTime(new Date(job?.at || fallback)), 'datetime-local')
    when.step = '1'
    const time = field('dailyTime', '每天执行时间', daily || dateTime(new Date(fallback)).slice(11, 16), 'time')
    const cron = field('cronExpression', 'Cron 表达式', job?.cron || '0 9 * * MON-FRI')
    const zone = field('scheduleZone', '时区', job?.timezone || zoneName)
    const policy = option('misfire', '错过执行时', [['latest', '只补最近一次'], ['skip', '跳过错过的任务']], job?.misfire || 'latest')
    const grid = el('div', 'scheduleGrid')
    grid.append(line('频率', kind), line('本地时间', when), line('执行时间', time), line('Cron 表达式', cron))
    const details = el('details', 'scheduleDetails')
    const more = el('summary', '', '更多安排')
    more.append(icon('chevron'))
    details.append(more, line('时区', zone), line('错过执行时', policy))
    if (job && (job.misfire === 'skip' || (job.cron && job.timezone !== zoneName))) details.open = true
    zone.oninvalid = () => { details.open = true }
    kind.onchange = () => {
      for (const [node, visible] of [[when, kind.value === 'once'], [time, kind.value === 'daily'], [cron, kind.value === 'cron'], [zone, kind.value !== 'once']]) {
        node.disabled = !visible
        node.parentElement.hidden = !visible
      }
    }
    kind.onchange()
    const warning = el('small', 'taskError')
    warning.setAttribute('role', 'alert')
    const saveButton = action('saveReminder', job ? '保存修改' : '设定时间')
    const actions = el('div', 'scheduleActions')
    const path = '/schedules' + (job ? '/' + encodeURIComponent(job.id) : '')
    let key, previous
    async function change(method, body) {
      if (saveButton.disabled) return
      const signature = JSON.stringify(body)
      if (previous !== signature) key = crypto.randomUUID()
      previous = signature
      warning.textContent = ''
      for (const b of actions.children) b.disabled = true
      const removing = method === 'DELETE' && actions.querySelector('#removeReminder')
      if (removing) removing.ariaBusy = 'true'
      try {
        await request(path, body, method === 'POST' ? key : undefined, method)
        if (removing) {
          if (form.isConnected) $('dialog').close()
          await erase(row)
          toast('计划已删除，已执行的任务仍会保留')
        }
        await refresh()
        if (form.isConnected) $('dialog').close()
      } catch (err) {
        warning.textContent = err.status === 400 ? '请检查时间、时区和五段 Cron 表达式。单次任务需要选择未来时间。' :
          err.status === 409 ? '任务正在派发或已更改，请刷新后重试。' : err.message
      } finally {
        if (removing) removing.ariaBusy = 'false'
        for (const b of actions.children) b.disabled = false
      }
    }
    form.onsubmit = e => {
      e.preventDefault()
      if (!title.value.trim()) return title.focus()
      const [h, m] = time.value.split(':').map(Number)
      const body = {
        timelineId: board.id, title: title.value.trim(), prompt: prompt.value.trim() || title.value.trim(),
        timezone: kind.value === 'once' ? zoneName : zone.value.trim(), misfire: policy.value,
      }
      if (kind.value === 'once') body.at = new Date(when.value).getTime()
      else body.cron = kind.value === 'daily' ? [m, h, '*', '*', '*'].join(' ') : cron.value.trim()
      change(job ? 'PUT' : 'POST', body)
    }
    form.append(line('任务名称', title), line('要做什么', prompt), grid, details,
      el('p', 'hint', '到点后我会开始新的任务。可以关掉网页，请保持服务运行。'), warning)
    if (job) {
      const last = board.tasks.find(t => t.id === job.lastTaskId)
      if (last) {
        const jump = action('openLastTask', '查看上次执行 · ' + stamp(job.lastAt), () => {
          $('dialog').close()
          go(last.sessionId)
        }, 'secondaryBtn')
        jump.type = 'button'
        form.append(jump)
      }
      const remove = action('removeReminder', '删除计划', () => change('DELETE'), 'secondaryBtn')
      remove.type = 'button'
      actions.append(remove)
      if (job.nextAt) {
        const toggle = action('toggleSchedule', job.enabled ? '暂停' : '恢复', () => change('PATCH', { enabled: !job.enabled }), 'secondaryBtn')
        toggle.type = 'button'
        actions.append(toggle)
        if (!job.enabled) form.append(el('small', 'hint', '保存后仍为暂停状态。恢复时从未来的时间开始。'))
      } else form.append(el('small', 'hint', '此计划已结束。选择新时间保存后，可再次启用。'))
    }
    actions.append(saveButton)
    form.append(actions)
    return { form, title }
  }
  function render(group) {
    for (const r of entries) {
      const daily = dailyTime(r.cron)
      const zone = r.timezone && r.timezone !== zoneName ? ' · ' + r.timezone : ''
      const caption = r.cron ? (daily ? '每天 ' + daily : '自定义周期') + zone : '单次 · ' + stamp(r.at)
      const node = item('calendar', r.title, caption, status(r), () => {
        const { form, title } = editor(r, node)
        modal('编辑定时任务', form)
        title.focus()
      })
      node.classList.add('reminder')
      group.append(node)
    }
  }
  return { sync, render, editor, hasEntries: () => entries.length > 0 }
}

export function mountWorkspace({
  modal, closePopovers, sidebar, sessionBucket,
  openSession, openTopic, state, request, refresh,
}) {
  const dialog = $('dialog')
  const allTabs = [...document.querySelectorAll('#profileTabs button')]
  let tabs = allTabs.filter(t => !t.hidden)
  const content = $('#profileContent')
  const wide = matchMedia('(min-width: 1080px)')
  const mobile = matchMedia('(max-width: 760px)')
  let tab = 'tasks', prev, agentName = load('agentName', 'XGbot')
  let bot = null, savingBot = false
  const schedule = schedules({ modal, state, request, refresh, go })
  const collapsed = new Set()

  function section(title, key = title) {
    const group = el('details', 'taskGroup')
    group.open = !collapsed.has(key)
    const head = el('summary', '', title)
    head.append(icon('chevron'))
    group.append(head)
    group.ontoggle = () => {
      if (group.isConnected) group.open ? collapsed.delete(key) : collapsed.add(key)
    }
    content.append(group)
    return group
  }
  function go(id) {
    narrowClose()
    openSession(id)
  }

  function newTask(topic) {
    const { board, topicIndex } = state()
    if (!board) return toast('暂时无法创建任务，请稍后再试')
    const form = el('form', 'localForm manualForm')
    const title = field('taskTitle', '任务名称', topic?.title || '')
    title.placeholder = '给任务起个名字'
    title.maxLength = 120
    const source = el('select')
    source.ariaLabel = '关联主题'
    source.add(new Option('按名称匹配已有主题', ''))
    for (const t of topicIndex.topics) source.add(new Option(t.title, t.id))
    source.value = topic?.id || ''
    const extract = el('input')
    extract.type = 'checkbox'
    const option = el('label', 'repeat')
    option.append(extract, '先整理最近的聊天')
    const help = el('small', 'hint', '创建后，发一条消息就可以开始了。')
    const submit = action('saveTask', '创建任务')
    const warning = el('small', 'taskError')
    warning.setAttribute('role', 'alert')
    form.append(title)
    if (topicIndex.topics.length) form.append(source)
    if (topicIndex.pending) form.append(option)
    form.append(help, warning, submit)
    let key, previous
    form.onsubmit = async e => {
      e.preventDefault()
      if (submit.disabled || !title.value.trim()) return
      const body = { timelineId: board.id, title: title.value.trim(), topicId: source.value, extractTopics: extract.checked }
      const signature = JSON.stringify(body)
      if (previous !== signature) key = crypto.randomUUID()
      previous = signature
      submit.disabled = true
      warning.textContent = ''
      submit.textContent = extract.checked ? '正在整理…' : '正在创建…'
      try {
        const task = await request('/tasks', body, key)
        await refresh(body.extractTopics)
        if (!form.isConnected) return
        dialog.close()
        go(task.sessionId)
      } catch (err) {
        warning.textContent = err.message.includes('More chat excerpts') ? '还有待整理的聊天，点击重试继续处理。'
          : err.message.includes('Invalid topic') ? '未能确认主题。可重试或取消整理后继续。' : err.message
        submit.disabled = false
        submit.textContent = '重试创建'
      }
    }
    if (topic) modal('从主题创建任务', form)
    else {
      const modes = el('div', 'taskModes')
      const manual = action('manualTask', '手动开始', () => choose(false), 'mode')
      const timed = action('reminders', '定时执行', () => choose(true), 'mode')
      manual.prepend(icon('chat'))
      timed.prepend(icon('calendar'))
      modes.append(manual, timed)
      let active = { form, title }, scheduled
      function choose(useTime) {
        if (active.form.querySelector('button:disabled')) return
        if (useTime) scheduled ??= schedule.editor()
        const target = useTime ? scheduled : { form, title }
        if (target.form === active.form) return
        target.title.value = active.title.value
        active.form.replaceWith(target.form)
        active = target
        manual.ariaPressed = String(!useTime)
        timed.ariaPressed = String(useTime)
        reveal(active.form)
      }
      manual.ariaPressed = 'true'
      timed.ariaPressed = 'false'
      modal('新建任务', modes, form)
    }
    title.focus()
    if (topic) title.select()
  }

  function evidence(data) {
    const list = el('div', 'evidence')
    for (const s of data.sources || []) {
      const quote = el('div')
      quote.append(el('small', '', (s.role === 'user' ? '我' : agentName) + ' · ' + new Date(s.at).toLocaleString('zh-CN')),
        el('p', '', s.text))
      list.append(quote)
    }
    return list
  }
  async function showBrief(task) {
    if (!task?.topicId) return
    try {
      const brief = await request('/tasks/' + encodeURIComponent(task.id) + '/brief')
      if (state().current.id !== task.sessionId) return
      modal('任务简报', el('h3', '', brief.objective), el('p', 'hint', '来源 · ' + brief.title + ' · 创建时版本 ' + brief.revision), evidence(brief))
    } catch (err) { toast(err.message) }
  }
  async function topicDetail(t) {
    try {
      const data = await request('/topics/' + encodeURIComponent(t.id))
      const actions = el('div', 'topicActions')
      actions.append(action('chatTopic', '继续聊', () => {
        dialog.close()
        narrowClose()
        openTopic(t)
      }, 'secondaryBtn'), action('taskFromTopic', '创建任务', () => newTask(t)))
      modal(t.title, el('p', 'hint', data.sources.length + ' 条原文 · 版本 ' + data.revision), evidence(data), actions)
    } catch (err) { toast(err.message) }
  }

  let extracting = false, query = ''
  function emptyPanel(glyph, title, description) {
    const box = el('div', 'empty panelEmpty')
    box.append(icon(glyph), el('strong', '', title), el('p', '', description))
    content.append(box)
  }
  function topics(index) {
    const extract = action('extractTopics', extracting ? '正在整理…' : '整理最近的聊天', async () => {
      extracting = true
      update()
      try {
        const result = await request('/topics/extract', {})
        toast(result.pending ? '已整理一批，剩余 ' + result.pending + ' 段' : '主题已更新')
        await refresh(true)
      } catch (err) {
        toast(err.message.includes('Invalid topic') ? '主题归属不明确，已保留原文。' : '暂时无法整理，请等当前聊天结束后重试。')
      } finally {
        extracting = false
        update()
      }
    }, 'panelButton')
    if (index.pending || extracting) {
      extract.disabled = extracting
      extract.prepend(icon(extracting ? 'refresh' : 'notes'))
      content.append(extract)
    }
    if (!index.topics.length) {
      emptyPanel('chat', '还没有主题', index.pending
        ? '整理后，你可以接着聊，也可以把一个主题变成任务。'
        : '聊过几轮后，就可以在这里把相关的对话整理到一起。')
      return
    }
    const search = field('topicSearch', '搜索主题', query, 'search')
    const list = el('div')
    search.oninput = () => {
      query = search.value
      list.replaceChildren()
      for (const t of index.topics.filter(t => t.title.toLowerCase().includes(query.trim().toLowerCase()))) {
        const n = item('chat', t.title, t.summary, t.revision + ' 段 · ' + sessionBucket(t.updatedAt), () => topicDetail(t))
        n.classList.add('topicItem')
        list.append(n)
      }
      if (!list.children.length) list.append(el('p', 'empty', '没有匹配的主题'))
    }
    search.oninput()
    content.append(search, list)
  }

  function tasks({ board, current, cards }) {
    const add = action('addTask', '新建任务', () => newTask(), 'panelButton')
    add.prepend(icon('plus'))
    add.disabled = !board
    content.append(add)
    if (board && current.id !== board.chatSessionId) content.append(item('chat', '回到主聊天', '', '', () => go(board.chatSessionId)))
    if (schedule.hasEntries()) schedule.render(section('定时任务', 'scheduled'))
    if (!board?.tasks.length) {
      emptyPanel('task', '还没有任务', '可以随时开始，也可以约个时间让我来做。')
    }
    const groups = new Map()
    for (const t of board?.tasks || []) {
      const card = cards.get(t.id)
      const label = card?.live ? '进行中' : sessionBucket(t.modified)
      if (!groups.has(label)) groups.set(label, section(label))
      const meta = card && taskLabels[card.status]
      const node = item(card?.live ? 'refresh' : t.scheduleId ? 'calendar' : 'task', t.title, card?.detail || t.preview,
        [meta, timeOf(t.modified)].filter(Boolean).join(' · '), () => go(t.sessionId))
      if (t.sessionId === current.id) node.setAttribute('aria-current', 'true')
      groups.get(label).append(node)
    }
  }

  // The grant returned by the server is authoritative. Enabling an app does not
  // sign in to an account or check the remote server's availability.
  const apps = el('div', 'appsList')
  const appTab = $('#profileTabs [data-tab=apps]')
  async function loadApps() {
    let data
    try { data = await request('/connectors') }
    catch { return }
    const external = data.connectors.filter(c => c.category === 'plugin')
    appTab.hidden = !external.length
    tabs = allTabs.filter(t => !t.hidden)
    syncTabs()
    apps.replaceChildren(...external.map(appCard))
  }

  function appCard(app) {
    const card = el('div', 'connectorCard')
    const badge = el('span', 'appIcon')
    const kind = app.sensitivity === 'financial' ? 'bank'
      : /mail|邮箱|邮件/i.test(app.name) ? 'mail'
      : /calendar|日程|日历/i.test(app.name) ? 'calendar'
      : /drive|file|cloud|文件|云盘/i.test(app.name) ? 'cloud'
      : /note|文档|笔记/i.test(app.name) ? 'notes' : 'apps'
    badge.append(icon(kind))
    const info = el('div', 'appInfo')
    const status = el('small')
    const name = el('div')
    name.append(el('strong', '', app.name))
    info.append(name, status)
    const action = button('', async () => {
      action.disabled = true
      action.ariaBusy = 'true'
      try {
        const { connectors } = await request('/connectors/' + encodeURIComponent(app.id), { enabled: !app.enabled }, undefined, 'PUT')
        const saved = connectors.find(c => c.id === app.id)
        if (!saved || saved.enabled === app.enabled) throw Error('连接状态未更新，请重试')
        app = saved
        sync()
        if (app.enabled) reveal(badge, 'scale(.75) rotate(-12deg)')
        else dissolve(action)
      } catch (err) { toast(err.message) }
      finally { action.disabled = false; action.ariaBusy = 'false' }
    }, 'appAction')
    action.dataset.connector = app.id
    function sync() {
      const label = app.enabled ? '断开' : '连接'
      action.textContent = label
      action.ariaLabel = label + ' ' + app.name
      card.classList.toggle('connected', app.enabled)
      const identity = app.identity
      const access = !identity?.granted_tools?.length ? '暂无授权' :
        ({ read: '只读', write: '可写入', read_write: '可读写' })[identity.access]
      status.textContent = app.enabled ? ['已连接', access].filter(Boolean).join(' · ')
        : access && access !== '暂无授权' ? '连接后' + access : '未连接'
    }
    sync()
    card.append(badge, info, action)
    const account = app.identity?.account_label
    if (account && account !== '已连接账号') info.append(el('small', '', account))
    const sensitive = app.sensitivity === 'financial' ? '财务数据' : app.sensitivity === 'sensitive' ? '敏感数据' : ''
    if (sensitive) {
      const tag = el('span', 'sensitive')
      tag.append(icon('shield'), sensitive)
      name.append(tag)
    }
    return card
  }

  function update() {
    const snap = state()
    const { current, board, topicIndex, cards } = snap
    if (!current || $('#profile').inert) return
    const activity = tab === 'tasks' && [...cards.values()].map(c => c.status + c.step).join('|')
    const deps = tab === 'tasks' ? [tab, current, board, activity]
      : tab === 'topics' ? [tab, topicIndex, extracting]
      : tab === 'identity' ? [tab, bot?.profile?.revision] : [tab]
    if (prev && deps.every((v, i) => v === prev[i])) return
    prev = deps
    const focus = document.activeElement?.id === 'topicSearch'
    content.replaceChildren()
    content.dataset.tab = tab
    if (tab === 'tasks') tasks(snap)
    if (tab === 'topics') topics(topicIndex)
    if (focus) $('#topicSearch')?.focus()
    if (tab === 'apps') {
      content.append(el('h3', 'panelTitle', '允许助手使用这些应用'), apps)
      if (apps.querySelector('.sensitive')) content.append(el('p', 'hint', '对外发送敏感或财务数据前，我会先问你。'))
      content.append(el('p', 'hint', '断开只会收回助手的使用权限。'))
    }
    if (tab === 'identity') {
      const p = bot?.profile
      if (!p) return content.append(el('p', 'hint', '暂时无法读取助手资料'))
      for (const [glyph, label, value, id] of [
        ['agent', '角色与职责', p.role || '希望我帮你处理哪些事？', 'botRole'],
        ['list', '做事习惯', p.requirements || '比如安排日程时留出通勤时间', 'botRequirements'],
        ['chat', '说话风格', p.tone || '比如先说结论，再列依据', 'botTone'],
      ]) {
        content.append(item(glyph, label, value, '', () => editAgent(id)))
      }
    }
  }

  function syncTabs() {
    $('#profileTabs').style.setProperty('--tab-count', String(tabs.length))
    $('#profileTabs').style.setProperty('--index', String(Math.max(0, tabs.findIndex(t => t.dataset.tab === tab))))
    for (const t of tabs) {
      const selected = t.dataset.tab === tab
      t.setAttribute('aria-selected', String(selected))
      t.tabIndex = selected ? 0 : -1
    }
  }

  function choose(btn) {
    const changed = tab !== btn.dataset.tab
    tab = btn.dataset.tab
    syncTabs()
    content.scrollTop = 0
    update()
    if (changed) reveal(content)
  }
  for (const b of allTabs) {
    b.onclick = () => choose(b)
    b.onkeydown = e => {
      if (!['ArrowLeft', 'ArrowRight'].includes(e.key)) return
      e.preventDefault()
      const idx = tabs.indexOf(b)
      if (idx < 0) return
      const next = tabs[(idx + (e.key === 'ArrowLeft' ? -1 : 1) + tabs.length) % tabs.length]
      next.focus()
      choose(next)
    }
  }
  function profile(open, persist = true) {
    if (open && mobile.matches) sidebar(false)
    if (wide.matches && persist) save('profileOpen', open)
    if (!open && $('#profile').contains(document.activeElement)) $('#portrait').focus({ preventScroll: true })
    $('#profile').inert = !open
    toggleDrawer('showProfile', open)
    $('#portrait').setAttribute('aria-expanded', String(open))
    if (open && tab !== 'tasks') choose(tabs[0])
    update()
    if (open && persist) $('#closeAgent').focus({ preventScroll: true })
  }
  function narrowClose() { if (!wide.matches) profile(false) }
  $('#portrait').onclick = () => profile($('#profile').inert)
  $('#closeAgent').onclick = () => profile(false)
  wide.onchange = () => profile(wide.matches && load('profileOpen', false), false)
  wide.onchange()
  choose(tabs[0])

  function displayName() {
    for (const id of ['#profileName', '#portraitName', '#greetingName']) setText($(id), agentName)
  }
  displayName()

  function syncBot(data) {
    if (!data?.profile) return
    if (bot?.profile && data.profile.revision < bot.profile.revision) return
    bot = data
    if (bot.profile.revision) agentName = bot.profile.name
    else if (bot.profile.name && agentName === 'XGbot') agentName = bot.profile.name
    displayName()
  }

  async function saveProfile(next, warning) {
    if (savingBot) return false
    savingBot = true
    update()
    try {
      syncBot(await request('/bot', next, undefined, 'PUT'))
      return true
    } catch (err) {
      const message = err.status === 409 ? '已在别处修改，请重新打开后再编辑。' : '保存失败，' + err.message
      if (warning) warning.textContent = message
      else toast(message)
      if (err.status === 409) await refresh()
      return false
    } finally {
      savingBot = false
      update()
    }
  }

  function editAgent(focus) {
    if (!bot?.profile) return toast('助手资料暂不可用，请刷新后重试。')
    const p = bot.profile
    const form = el('form', 'localForm scheduleForm')
    function entry(id, label, value, limit, placeholder, multiline = false) {
      const input = el(multiline ? 'textarea' : 'input')
      input.id = id
      input.value = value || ''
      input.maxLength = limit
      input.placeholder = placeholder
      const line = el('label')
      line.append(el('span', '', label), input)
      form.append(line)
      return input
    }
    const name = entry('agentName', '助手名称', agentName, 24, '例如 小星')
    name.required = true
    const role = entry('botRole', '角色与职责', p.role, 120, '例如 负责跟进项目的个人助理')
    const requirements = entry('botRequirements', '做事习惯', p.requirements, 4000, '例如，安排日程时给我留出通勤时间', true)
    const tone = entry('botTone', '说话风格', p.tone, 1000, '例如，先说结论，再列依据', true)
    const warning = el('small', 'taskError')
    warning.setAttribute('role', 'alert')
    const submit = action('saveAgent', '保存')
    form.append(el('p', 'hint', '应用于这个工作区的聊天、任务和定时任务。'), warning, submit)
    form.onsubmit = async e => {
      e.preventDefault()
      if (!name.value.trim()) return name.focus()
      submit.disabled = true
      const ok = await saveProfile({
        revision: p.revision,
        name: name.value.trim(),
        role: role.value,
        requirements: requirements.value,
        tone: tone.value,
      }, warning)
      if (ok && form.isConnected) dialog.close()
      submit.disabled = false
    }
    modal('编辑助手资料', form)
    if (focus) form.querySelector('#' + focus).focus()
    else name.select()
  }
  $('#editAgent').onclick = () => editAgent()

  function preview(title, text) {
    const body = el('div', 'markdown docPreview')
    body.append(markdown(text))
    const copy = button('复制原文', async () => {
      try { await navigator.clipboard.writeText(text); copy.textContent = '已复制' }
      catch { body.replaceChildren(el('pre', '', text)); copy.textContent = '请选中原文复制' }
    }, 'secondaryBtn', 'copy')
    modal(title, body, button('下载 Markdown', () => download(title, text), 'secondaryBtn', 'download'), copy)
  }

  const canExportRow = row => ((row.kind === 'user' || row.kind === 'text') && row.text) || answeredQuestion(row)
  const canExport = () => state().current.chat.rows.some(canExportRow)
  $('#exportMenu').onclick = () => {
    closePopovers()
    const entry = (name, text) => '## ' + name + '\n\n' + text
    const text = state().current.chat.rows.filter(canExportRow).map(r => {
      const response = answeredQuestion(r)
      return response ? entry(agentName, response.question) + '\n\n' + entry('我', response.answer)
        : entry(r.kind === 'user' ? '我' : agentName, r.text)
    }).join('\n\n')
    if (!text) return toast('当前没有可导出的对话')
    download(state().current.title, text)
  }

  const systemDark = matchMedia('(prefers-color-scheme: dark)')
  let theme = load('theme', 'light')
  const effectiveTheme = () => theme === 'system' ? (systemDark.matches ? 'dark' : 'light') : theme
  function applyTheme() {
    const root = document.documentElement
    root.dataset.theme = effectiveTheme()
    $('meta[name="theme-color"]').content = getComputedStyle(root).getPropertyValue('--bg-canvas').trim()
  }
  systemDark.onchange = applyTheme
  applyTheme()

  function appearance() {
    const row = el('section', 'settingsRow appearance')
    const choices = el('div', 'buiSegmented')
    choices.setAttribute('role', 'group')
    choices.ariaLabel = '外观'
    for (const [id, label, glyph] of [['light', '浅色', 'sun'], ['dark', '深色', 'moon'], ['system', '跟随系统', 'monitor']]) {
      const pick = button('', () => {
        if (theme === id) return
        theme = id
        save('theme', id)
        for (const other of choices.children) other.ariaPressed = String(other === pick)
        document.activeViewTransition?.skipTransition()
        if (document.startViewTransition && motionAllowed() && effectiveTheme() !== document.documentElement.dataset.theme) {
          // Cancelled snapshots reject ready, but still apply the requested theme.
          document.startViewTransition(applyTheme).ready.catch(() => {})
        } else applyTheme()
      }, 'buiSegItem')
      pick.dataset.theme = id
      pick.ariaPressed = String(theme === id)
      const scene = el('span', 'themeScene')
      scene.setAttribute('aria-hidden', 'true')
      scene.append(el('i'), icon('check'))
      const caption = el('span', 'themeLabel', label)
      caption.prepend(icon(glyph))
      pick.append(scene, caption)
      choices.append(pick)
    }
    row.append(el('h3', '', '外观'), choices)
    return row
  }

  function connection(online) {
    document.body.classList.toggle('online', online)
    $('#offlineBanner').toggleAttribute('hidden', online)
    setText($('#connection span'), online ? '在线' : '离线')
  }

  return { update, profile, appearance, connection, preview, showBrief, syncSchedules: schedule.sync, syncBot, loadApps, canExport }
}
