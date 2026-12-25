import { $, button, el, icon } from './dom.mjs'
import { markdown, toast } from './view.mjs'
import { taskLabels } from './timeline.mjs'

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
  function edit(job) {
    const { board } = state()
    if (!board) return toast('请先连接时间线')
    const form = el('form', 'localForm scheduleForm')
    const title = field('reminderTitle', '任务名称', job?.title || '')
    title.maxLength = 200
    const prompt = el('textarea')
    prompt.id = 'schedulePrompt'
    prompt.ariaLabel = '执行指令'
    prompt.placeholder = '告诉助手要做什么，留空时使用任务名称'
    prompt.value = job?.prompt || ''
    const daily = job?.cron?.match(/^(\d+) (\d+) \* \* \*$/)
    const kind = option('scheduleKind', '频率', [['once', '仅一次'], ['daily', '每天'], ['cron', '自定义 Cron']],
      daily ? 'daily' : job?.cron ? 'cron' : 'once')
    const fallback = Date.now() + 3600000
    const when = field('reminderTime', '执行时间', dateTime(new Date(job?.at || fallback)), 'datetime-local')
    when.step = '1'
    const time = field('dailyTime', '每天执行时间', daily ? daily[2].padStart(2, '0') + ':' + daily[1].padStart(2, '0')
      : dateTime(new Date(fallback)).slice(11, 16), 'time')
    const cron = field('cronExpression', 'Cron 表达式', job?.cron || '0 9 * * MON-FRI')
    const zone = field('scheduleZone', '时区', job?.timezone || zoneName)
    const policy = option('misfire', '错过执行时', [['latest', '只补最近一次'], ['skip', '跳过错过的任务']], job?.misfire || 'latest')
    const grid = el('div', 'scheduleGrid')
    grid.append(line('频率', kind), line('本地时间', when), line('执行时间', time), line('分 时 日 月 星期', cron), line('时区', zone), line('错过执行时', policy))
    kind.onchange = () => {
      for (const [node, visible] of [[when, kind.value === 'once'], [time, kind.value === 'daily'], [cron, kind.value === 'cron'], [zone, kind.value !== 'once']]) {
        node.disabled = !visible
        node.parentElement.hidden = !visible
      }
    }
    kind.onchange()
    const warning = el('small', 'taskError')
    warning.setAttribute('role', 'alert')
    const saveButton = action('saveReminder', job ? '保存修改' : '创建预定任务')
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
      try {
        await request(path, body, method === 'POST' ? key : undefined, method)
        await refresh()
        if (form.isConnected) $('dialog').close()
      } catch (err) {
        warning.textContent = err.status === 400 ? '请检查时间、时区和五段 Cron 表达式。单次任务需要选择未来时间。' :
          err.status === 409 ? '任务正在派发或已更改，请刷新后重试。' : err.message
      } finally { for (const b of actions.children) b.disabled = false }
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
    form.append(line('任务名称', title), line('执行指令', prompt), grid,
      el('p', 'hint', '由 XGbot 服务自动执行，关闭页面后仍会运行。每次生成独立任务，需要审批时会等待确认。'), warning)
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
    modal(job ? '编辑预定任务' : '预定任务', form)
    title.focus()
  }
  function render(group) {
    for (const r of entries) {
      const caption = r.cron ? r.cron + ' · ' + r.timezone : '单次 · ' + stamp(r.at)
      const node = item('calendar', r.title, caption, status(r), () => edit(r))
      node.classList.add('reminder')
      group.append(node)
    }
    group.append(action('reminders', '新建预定任务', () => edit(), 'allTasks'))
  }
  return { sync, render, count: () => entries.filter(r => r.enabled).length }
}

export function mountWorkspace({
  modal, openSettings, closePopovers, sidebar, sessionBucket,
  openSession, openTopic, state, buildSegmented, request, refresh,
}) {
  const dialog = $('dialog')
  const tabs = [...document.querySelectorAll('#profileTabs button')]
  const content = $('#profileContent')
  const wide = matchMedia('(min-width: 1080px)')
  const mobile = matchMedia('(max-width: 760px)')
  let tab = 'tasks', prev, agentName = load('agentName', 'XGbot')
  let bot = null, savingBot = false
  let connectors = [], rules = [], connVer = 0, savingConn = false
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
    if (!board) return toast('请先连接时间线')
    const form = el('form', 'localForm')
    const title = field('taskTitle', '任务名称', topic?.title || '')
    title.maxLength = 120
    const source = el('select')
    source.ariaLabel = '关联主题'
    source.add(new Option('按名称匹配已有主题', ''))
    for (const t of topicIndex.topics) source.add(new Option(t.title, t.id))
    source.value = topic?.id || ''
    const extract = el('input')
    extract.type = 'checkbox'
    const option = el('label', 'repeat')
    option.append(extract, '先用模型整理最近的聊天')
    option.hidden = !topicIndex.pending
    const help = el('small', 'hint', '只引用一个主题的相关片段。创建后，发送第一条消息开始执行。')
    const submit = action('saveTask', '创建任务')
    const warning = el('small', 'taskError')
    warning.setAttribute('role', 'alert')
    form.append(title, source, option, help, warning, submit)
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
    modal('新建任务', form)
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
  function topics(index) {
    const extract = action('extractTopics', extracting ? '正在整理主题…' : index.pending ? '整理最近聊天 · ' + index.pending + ' 段' : '暂无待整理的聊天', async () => {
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
    extract.disabled = extracting || !index.pending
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
      if (!list.children.length) list.append(el('p', 'empty', query ? '没有匹配的主题' : '聊天整理后，主题会出现在这里。'))
    }
    search.oninput()
    content.append(extract, el('p', 'hint', '自动使用快模型归纳聊天，可按主题继续聊或创建任务。'), search, list)
  }

  function tasks({ board, current, cards }) {
    const add = action('addTask', '新建任务', () => newTask(), 'panelButton')
    add.prepend(icon('plus'))
    add.disabled = !board
    content.append(add)
    if (board && current.id !== board.chatSessionId) content.append(item('chat', '主聊天', '回到时间线', '', () => go(board.chatSessionId)))
    schedule.render(section('预定任务 · ' + schedule.count(), 'scheduled'))
    if (!board?.tasks.length) {
      section('我的任务').append(el('p', 'empty', '还没有任务。可以从主题创建，也可以直接新建。'))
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

  async function reloadConnectorsAndRules() {
    try {
      const [cRes, rRes] = await Promise.all([
        request('/connectors').catch(() => null),
        request('/rules').catch(() => null),
      ])
      if (cRes?.connectors) connectors = cRes.connectors
      if (rRes?.rules) rules = rRes.rules
      connVer++
      update()
    } catch { /* ignore when offline */ }
  }

  function renderConnectorsAndRules(permission) {
    const guardSec = section('流畅安全保护', 'guardSummary')
    guardSec.append(
      el('p', 'hint', '常规操作与连接器已授权的安全能力默认流畅放行；仅破坏性命令、高危外部动作及读取敏感数据后的对外发送会提醒你确认。'),
      item('shield', permission.label, '点击在设置中调整确认偏好', '', () => openSettings('general')),
    )

    const enabledCount = connectors.filter(c => c.enabled).length
    const connSec = section(`已连接应用 · ${enabledCount}/${connectors.length}`, 'connectorsList')
    if (!connectors.length) {
      connSec.append(el('p', 'empty', '正在加载已连接应用…'))
      reloadConnectorsAndRules()
    } else {
      connSec.append(el('p', 'hint', '能力边界由每个连接器按当前连接身份返回的权限自动隔离，未启用的连接器对应工具不会暴露给模型。'))
      for (const c of connectors) {
        const card = el('div', 'connectorCard')
        const head = el('div', 'connectorHead')
        const toggle = el('input')
        toggle.type = 'checkbox'
        toggle.setAttribute('role', 'switch')
        toggle.ariaLabel = c.name
        toggle.dataset.connector = c.id
        toggle.checked = Boolean(c.enabled)
        toggle.disabled = savingConn
        toggle.onchange = async () => {
          savingConn = true
          update()
          try {
            const res = await request('/connectors/' + encodeURIComponent(c.id), { enabled: toggle.checked }, undefined, 'PUT')
            if (res?.connectors) connectors = res.connectors
            connVer++
            toast(toggle.checked ? `已开启「${c.name}」` : `已关闭「${c.name}」`)
          } catch (err) {
            toast(err.message)
          } finally {
            savingConn = false
            update()
          }
        }
        head.append(el('strong', '', c.name), toggle)
        const meta = el('div', 'connectorMeta')
        meta.append(el('span', 'connectorBadge ' + (c.enabled ? 'ok' : ''), c.capability_summary || (c.enabled ? '已启用' : '已关闭')))
        if (c.identity?.account_label) meta.append(el('span', 'connectorBadge', c.identity.account_label))
        if (c.sensitivity === 'financial') meta.append(el('span', 'connectorBadge sensitive', '财务数据防泄露保护'))
        else if (c.sensitivity === 'sensitive') meta.append(el('span', 'connectorBadge sensitive', '敏感数据防泄露保护'))
        card.append(head, el('p', 'connectorDesc', c.description || ''), meta)
        connSec.append(card)
      }
    }

    const ruleSec = section(`我的规则 · ${rules.length}`, 'customRules')
    ruleSec.append(el('p', 'hint', '用自然语言补充长期偏好；规则冲突时，「先问我」始终优先。'))
    const form = el('form', 'ruleForm')
    const actSel = el('select')
    actSel.id = 'customRuleAction'
    actSel.add(new Option('先问我（优先）', 'ask_first'))
    actSel.add(new Option('自动允许', 'allow'))
    const ruleInput = field('customRuleInput', '例如：修改重要文件前先问我…', '')
    const addBtn = action('addCustomRule', '添加规则', null, 'secondaryBtn')
    form.onsubmit = async e => {
      e.preventDefault()
      const text = ruleInput.value.trim()
      if (!text) return
      try {
        const res = await request('/rules', { action: actSel.value, text })
        if (res?.rules) rules = res.rules
        ruleInput.value = ''
        connVer++
        toast('规则已保存')
        update()
      } catch (err) { toast(err.message) }
    }
    form.append(actSel, ruleInput, addBtn)
    ruleSec.append(form)
    if (!rules.length) {
      ruleSec.append(el('p', 'empty', '暂未添加自定义规则，默认按流畅白名单与高危红线运行。'))
    } else {
      for (const r of rules) {
        const row = el('div', 'ruleItem')
        const main = el('div', 'ruleItemMain')
        main.append(
          el('span', 'connectorBadge ' + (r.action === 'ask_first' ? 'sensitive' : 'ok'), r.action === 'ask_first' ? '先问我' : '自动允许'),
          el('span', 'ruleItemText', r.text),
        )
        const del = button('删除', async () => {
          try {
            const res = await request('/rules/' + encodeURIComponent(r.id), undefined, undefined, 'DELETE')
            if (res?.rules) rules = res.rules
            connVer++
            update()
          } catch (err) { toast(err.message) }
        }, 'ruleDelBtn')
        row.append(main, del)
        ruleSec.append(row)
      }
    }
  }

  function update() {
    const snap = state()
    const { current, health, permission, board, topicIndex, cards } = snap
    if (!current || $('#profile').inert) return
    const activity = tab === 'tasks' && [...cards.values()].map(c => c.status + c.step).join('|')
    const deps = [tab, current, current.busy, current.model,
      permission, health.model, health.provider, board, topicIndex, activity, extracting, agentName, bot, savingBot, connVer, savingConn]
    if (prev && deps.every((v, i) => v === prev[i])) return
    prev = deps
    const focus = document.activeElement?.id === 'topicSearch'
    content.replaceChildren()
    content.dataset.tab = tab
    if (tab === 'tasks') tasks(snap)
    if (tab === 'topics') topics(topicIndex)
    if (focus) $('#topicSearch')?.focus()
    if (tab === 'permissions') renderConnectorsAndRules(permission)
    if (tab === 'identity') {
      const p = bot?.profile
      const identity = section('助手资料')
      identity.append(item('agent', agentName, p?.role || '设置角色与职责', '编辑资料', editAgent))
      if (p) {
        for (const [label, value] of [['长期需求', p.requirements], ['话术偏好', p.tone]]) {
          const text = el('button', 'botNote')
          text.append(el('small', '', label), el('span', '', value || '点击添加'))
          text.onclick = editAgent
          identity.append(text)
        }
      }
      const enabledConn = connectors.filter(c => c.enabled).length
      section('能力与连接').append(
        item('shield', `已启用 ${enabledConn} 个连接器`, '管理连接器权限与规则', '', () => choose(tabs.find(t => t.dataset.tab === 'permissions'))),
      )
      section('模型与记忆').append(
        item('atom', current.model || health.model || '默认模型', health.provider || '', '管理模型配置', () => openSettings('models')),
        item('memory', '长期记忆', '查看与维护长期记忆', '', () => openSettings('memory')),
      )
    }
  }

  function choose(btn) {
    if (!btn) btn = tabs[0]
    if (!btn) return
    tab = btn.dataset.tab
    $('#profileTabs').style.setProperty('--tab-count', String(tabs.length))
    $('#profileTabs').style.setProperty('--index', String(Math.max(0, tabs.indexOf(btn))))
    for (const t of tabs) {
      t.setAttribute('aria-selected', String(t === btn))
      t.tabIndex = t === btn ? 0 : -1
    }
    content.scrollTop = 0
    update()
  }
  for (const b of tabs) {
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
    $('#profile').inert = !open
    document.body.classList.toggle('showProfile', open)
    $('#portrait').setAttribute('aria-expanded', String(open))
    if (open && tab !== 'tasks') choose(tabs[0])
    update()
  }
  function narrowClose() { if (!wide.matches) profile(false) }
  $('#portrait').onclick = () => {
    if (!$('#profile').inert && tab !== 'tasks') choose(tabs[0])
    else profile($('#profile').inert)
  }
  $('#closeAgent').onclick = () => profile(false)
  wide.onchange = () => profile(wide.matches && load('profileOpen', false), false)
  wide.onchange()
  choose(tabs[0])

  function displayName() {
    for (const id of ['#profileName', '#portraitName', '#greetingName']) $(id).textContent = agentName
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

  function editAgent() {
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
    const requirements = entry('botRequirements', '长期需求', p.requirements, 4000, '每次处理任务都需要遵守的要求', true)
    const tone = entry('botTone', '话术偏好', p.tone, 1000, '例如 先说结论，再列依据', true)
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
    name.select()
  }
  $('#editAgent').onclick = editAgent

  function preview(title, text) {
    const body = el('div', 'markdown docPreview')
    body.append(markdown(text))
    const copy = button('复制原文', async () => {
      try { await navigator.clipboard.writeText(text); copy.textContent = '已复制' }
      catch { body.replaceChildren(el('pre', '', text)); copy.textContent = '请选中原文复制' }
    }, 'secondaryBtn', 'copy')
    modal(title, body, button('下载 Markdown', () => download(title, text), 'secondaryBtn', 'download'), copy)
  }

  function transcriptText() {
    return state().current.chat.rows.filter(r => (r.kind === 'user' || r.kind === 'text') && r.text)
      .map(r => '## ' + (r.kind === 'user' ? '我' : agentName) + '\n\n' + r.text).join('\n\n')
  }
  $('#exportMenu').onclick = () => {
    closePopovers()
    const text = transcriptText()
    if (!text) return toast('当前没有可导出的对话')
    download(state().current.title, text)
  }

  const systemDark = matchMedia('(prefers-color-scheme: dark)')
  let theme = load('theme', 'light')
  function applyTheme() {
    document.documentElement.dataset.theme = theme === 'system' ? (systemDark.matches ? 'dark' : 'light') : theme
  }
  systemDark.onchange = applyTheme
  applyTheme()

  function appearance() {
    const row = el('div', 'settingsRow')
    row.append(el('strong', '', '外观'), buildSegmented([
      { id: 'light', label: '浅色' }, { id: 'dark', label: '深色' }, { id: 'system', label: '跟随系统' },
    ], theme, next => {
      theme = next
      save('theme', next)
      applyTheme()
      row.replaceWith(appearance())
    }))
    return row
  }

  function connection(online) {
    document.body.classList.toggle('online', online)
    $('#offlineBanner').hidden = online
    $('#connection span').textContent = online ? '已连接' : '连接断开'
  }

  return { update, profile, appearance, connection, preview, showBrief, syncSchedules: schedule.sync, syncBot, reloadConnectorsAndRules }
}
