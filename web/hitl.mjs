import { $, button, el, icon } from './dom.mjs'
import { buildResolutions, canReconcile } from './events.mjs'
import { editPreview, toolRenderer } from './tools.mjs'
import { toast } from './view.mjs'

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

function parseAskOption(raw) {
  const m = /^(.*?)\s*[(（]\s*(?:推荐|recommended)\s*[)）]\s*$/i.exec(raw)
  if (!m) return { raw, label: raw, recommended: false }
  const clean = m[1].trim() || raw
  return { raw, label: clean, recommended: true }
}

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

export function createHitlDock({ decide, onReconcile }) {
  let lastHitlKey = ''
  let leavingAskKey = ''
  const askDrafts = new Map()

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

  function buildAskUserCard(session, row, totalPending, dock) {
    const args = row.args || {}
    const question = String(args.question || '请补充你的选择或信息').trim()
    const detail = String(args.detail || '').trim()
    const options = Array.isArray(args.options)
      ? args.options.map(v => String(v ?? '').trim()).filter(Boolean).slice(0, 8)
      : []
    const multi = Boolean(args.multi_select)
    const allowCustom = args.allow_custom !== false
    const placeholder = String(args.placeholder || (options.length ? '或输入自定义回复…' : '输入你的回复…'))
    const draftKey = `${session.id || ''}:${row.id}`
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

  function render(session) {
    const dock = $('#hitlDock')
    if (!dock || !session) return
    const { chat, busy } = session
    const pendingApprovals = chat.rows.filter(r => r.kind === 'tool' && r.state === 'approval')
    if (pendingApprovals.length) {
      const row = pendingApprovals[0]
      if (leavingAskKey && (row.approvalId === leavingAskKey || row.id === leavingAskKey)) return
      const key = ['approval', row.id, row.name, row.approvalId || '', row.pending ? 1 : 0, row.risk || '', row.scopeKey || '', pendingApprovals.length].join('|')
      if (lastHitlKey === key && !dock.hidden) return
      lastHitlKey = key

      if (row.name === 'ask_user') {
        dock.replaceChildren(buildAskUserCard(session, row, pendingApprovals.length, dock))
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
      if (risk === 'high') titleWrap.append(el('span', 'hitlBadge high', '高风险'))
      head.append(titleWrap)
      if (pendingApprovals.length > 1) head.append(el('span', 'hitlQueue', `1 / ${pendingApprovals.length}`))

      const details = el('details', 'hitlDetails')
      details.append(el('summary', 'hitlDetailsToggle', '查看详情'))
      details.ontoggle = () => {
        if (details.open && details.childElementCount === 1) details.append(buildHitlDetails(row))
      }

      const actions = el('div', 'hitlActions')
      const canAllowSession = Boolean(row.scopeKey) && risk !== 'high'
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

      if (row.reason) card.append(head, el('p', 'hitlReason', row.reason), actions)
      else card.append(head, actions)
      dock.replaceChildren(card)
      dock.hidden = false
      return
    }

    if (!busy && canReconcile(chat.run)) {
      const ids = chat.run.needsReview || []
      const key = ['reconcile', session.id || '', ids.join(',')].join('|')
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
      btns.append(button('核实并继续', () => onReconcile(session), 'hitlBtn approve btnPrimary'))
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

  function reset() {
    lastHitlKey = ''
  }

  return { render, reset }
}

export function openReconcileModal(s, { modal, dialog, getCurrent, onSubmit }) {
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
  form.append(el('button', 'btnPrimary', '提交核实并继续'))
  form.onsubmit = e => {
    e.preventDefault()
    if (getCurrent() !== s || s.busy || cursor !== s.chat.run) return dialog.close()
    try {
      const choices = Object.fromEntries(
        ids.map(id => {
          const { select, resultInput } = controlsById.get(id)
          return [id, { outcome: select.value, result: resultInput.value }]
        }),
      )
      const resolutions = buildResolutions(ids, choices)
      dialog.close()
      onSubmit(s, resolutions)
    } catch (err) { toast(err.message) }
  }
  modal('核实工具副作用', form)
}
