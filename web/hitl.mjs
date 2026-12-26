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

export function createHitlDock({ decide, onReconcile, updateSend }) {
  let lastHitlKey = ''
  // Only the foreground question of a live session owns an editable draft.
  const askDrafts = new WeakMap()
  let reply
  function clearReply() {
    reply?.field.remove()
    reply = null
  }

  window.addEventListener('keydown', e => {
    if (e.metaKey || e.ctrlKey || e.altKey) return
    if (document.querySelector('dialog[open]')) return
    const active = document.activeElement
    if (active && (active.tagName === 'INPUT' || active.tagName === 'TEXTAREA' || active.tagName === 'SELECT' || active.isContentEditable)) {
      return
    }
    const card = $('#hitlDock:not([hidden]) .askCard')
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

  function buildAskUserCard(session, row, totalPending) {
    const args = row.args || {}
    const question = String(args.question || '请补充你的选择或信息').trim()
    const detail = String(args.detail || '').trim()
    const options = Array.isArray(args.options)
      ? args.options.map(v => String(v ?? '').trim()).filter(Boolean).slice(0, 8)
      : []
    const multi = Boolean(args.multi_select)
    const allowCustom = args.allow_custom !== false
    const placeholder = String(args.placeholder || (options.length ? '也可以直接回答…' : '输入你的回答…'))
    const id = row.approvalId || row.id
    const draft = askDrafts.get(session)
    const savedDraft = draft?.id === id ? draft : { picked: [], custom: '' }

    const card = el('section', 'hitlCard askCard')
    card.dataset.kind = 'ask_user'
    card.dataset.risk = 'input'

    const head = el('div', 'hitlHead askHead')
    const titleWrap = el('div', 'hitlTitle askTitle')
    titleWrap.append(icon('chat'), el('strong', '', question))
    head.append(titleWrap)
    if (totalPending > 1) head.append(el('span', 'hitlQueue', `1 / ${totalPending}`))
    async function submit(decision, opts) {
      if (row.pending) return
      if (await decide(row, decision, opts) && askDrafts.get(session)?.id === id) askDrafts.delete(session)
    }
    const dismissBtn = button('', () => {
      submit('reject', { reason: '用户跳过了该提问' })
    }, 'icon askDismiss', 'x')
    dismissBtn.disabled = Boolean(row.pending)
    dismissBtn.ariaLabel = dismissBtn.title = '跳过此提问 (Esc)'
    head.append(dismissBtn)
    card.append(head)

    if (detail) card.append(el('p', 'askDetail', detail))

    const submitAnswer = (answerText, selectedList = []) => {
      const clean = String(answerText || '').trim()
      if (!clean || row.pending) return
      const updatedArgs = { ...args, _answer: clean, _selected: selectedList.length ? selectedList : [clean] }
      submit('approve', { updatedArgs })
    }

    const picked = new Set(multi || row.pending ? savedDraft.picked.filter(o => options.includes(o)) : [])
    const saveDraft = () => {
      askDrafts.set(session, { id, picked: [...picked], custom: reply?.field.value, composing: reply?.field.hidden })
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
        btn.classList.toggle('chosen', picked.has(rawOpt))
        btn.ariaPressed = String(picked.has(rawOpt))
        btn.onclick = () => {
          if (!multi) {
            picked.add(rawOpt)
            saveDraft()
            submitAnswer(parsed.label, [parsed.label])
            return
          }
          if (picked.has(rawOpt)) picked.delete(rawOpt)
          else picked.add(rawOpt)
          btn.classList.toggle('chosen', picked.has(rawOpt))
          btn.setAttribute('aria-pressed', String(picked.has(rawOpt)))
          if (confirmMultiBtn) confirmMultiBtn.disabled = picked.size === 0
          saveDraft()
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
        confirmMultiBtn.disabled = Boolean(row.pending) || picked.size === 0
        rowActions.append(confirmMultiBtn)
        card.append(rowActions)
      }
    }

    if (allowCustom || !options.length) {
      // Both drafts keep their own owner. An incoming question must never
      // change the destination of a message the user is already typing.
      const prompt = $('#prompt')
      const field = el('textarea', 'askInput')
      field.rows = 1
      field.placeholder = placeholder
      field.ariaLabel = question
      field.value = savedDraft.custom || ''
      field.disabled = Boolean(row.pending)
      field.hidden = savedDraft.composing ?? !!(prompt.value || !$('#attachments').hidden)
      reply = { field, submit: () => submitAnswer(field.value) }
      prompt.before(field)
      field.oninput = () => { saveDraft(); updateSend() }
      const mode = button('', () => {
        field.hidden = !field.hidden
        label()
        saveDraft()
        updateSend()
        const active = field.hidden ? prompt : field
        active.focus()
      }, 'askMode')
      function label() {
        mode.textContent = field.hidden ? '回答问题' : '另发消息'
      }
      label()
      mode.disabled = field.disabled
      dismissBtn.before(mode)
      if (!options.length && !field.hidden) queueMicrotask(() => field.focus())
    }

    return card
  }

  function render(session, pendingApprovals) {
    const dock = $('#hitlDock')
    if (!dock || !session) return
    const { chat, busy } = session
    if (pendingApprovals.length) {
      const row = pendingApprovals[0]
      const key = ['approval', session.id, row.id, row.name, row.approvalId || '', row.pending ? 1 : 0, row.risk || '', row.scopeKey || '', pendingApprovals.length].join('|')
      if (lastHitlKey === key && !dock.hidden) return
      lastHitlKey = key
      clearReply()

      if (row.name === 'ask_user') {
        dock.replaceChildren(buildAskUserCard(session, row, pendingApprovals.length))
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
      const displayLabel = row.connectorName && row.name.startsWith('mcp_')
        ? row.connectorName + ' · ' + row.name : renderer.label || row.name
      titleWrap.append(
        icon('shield'),
        el('strong', '', displayLabel),
        target ? el('span', 'hitlTarget', target) : '',
      )
      if (risk === 'high') titleWrap.append(el('span', 'hitlBadge high', '高风险'))
      head.append(titleWrap)
      if (pendingApprovals.length > 1) head.append(el('span', 'hitlQueue', `1 / ${pendingApprovals.length}`))

      const actions = el('div', 'hitlActions')
      if (Object.keys(row.args || {}).length) {
        const details = el('details', 'hitlDetails')
        details.append(el('summary', 'hitlDetailsToggle', '查看详情'))
        details.ontoggle = () => {
          if (details.open && details.childElementCount === 1) details.append(buildHitlDetails(row))
        }
        actions.append(details)
      }
      const canAllowSession = Boolean(row.scopeKey) && risk !== 'high'
      const btns = el('div', 'hitlBtns')
      const rejectBtn = button('拒绝', () => decide(row, 'reject'), 'hitlBtn reject')
      rejectBtn.disabled = Boolean(row.pending)
      btns.append(rejectBtn)
      if (canAllowSession) {
        const sessionBtn = button('本次聊天允许同类', () => decide(row, 'allow_session'), 'hitlBtn allowSession')
        sessionBtn.disabled = Boolean(row.pending)
        btns.append(sessionBtn)
      }
      const approveBtn = button(row.pending ? '提交中…' : '允许本次', () => decide(row, 'approve'), 'hitlBtn approve btnPrimary')
      approveBtn.disabled = Boolean(row.pending)
      btns.append(approveBtn)
      actions.append(btns)

      if (row.reason) card.append(head, el('p', 'hitlReason', row.reason), actions)
      else card.append(head, actions)
      dock.replaceChildren(card)
      dock.hidden = false
      return
    }

    if (!busy) askDrafts.delete(session)
    if (reply) clearReply()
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
      titleWrap.append(icon('shield'), el('strong', '', '上次操作中断了'), el('span', 'hitlBadge high', `${ids.length} 项待核实`))
      head.append(titleWrap)
      const actions = el('div', 'hitlActions')
      actions.append(el('span', 'hitlText', '为避免重复执行，请先确认哪些操作已经完成。'))
      const btns = el('div', 'hitlBtns')
      const review = button('核实并继续', () => onReconcile(session), 'hitlBtn approve btnPrimary')
      review.id = 'reconcile'
      btns.append(review)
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

  return { render, get reply() { return reply?.field.hidden ? null : reply } }
}

export function openReconcileModal(s, { modal, dialog, getCurrent, onSubmit }) {
  const cursor = s.chat.run
  const ids = cursor?.needsReview || []
  if (!ids.length) return
  const form = el('form', 'reconcileForm')
  form.append(el('p', '', '我无法确定操作是否已经生效。请先检查文件或应用，再逐项填写实际结果。'))
  const controlsById = new Map()
  for (const id of ids) {
    const call = s.chat.calls.get(id)
    const card = el('div', 'reconcileItem')
    const label = toolRenderer(call?.name).label || call?.name || '操作'
    card.append(el('strong', '', [label, call && shortTargetName(call)].filter(Boolean).join(' · ')))
    const details = el('details', 'hitlDetails')
    details.append(el('summary', 'hitlDetailsToggle', '查看详情'), el('small', '', id))
    if (call?.args) details.append(buildHitlDetails(call))
    card.append(details)
    const select = el('select')
    select.ariaLabel = label + '的执行状态'
    for (const [val, label] of [
      ['completed', '已完成，填写结果'],
      ['failed', '已失败，填写原因'],
      ['not_executed', '确认未执行，允许重新执行'],
    ]) {
      const opt = el('option', '', label)
      opt.value = val
      select.append(opt)
    }
    const resultInput = el('input')
    resultInput.ariaLabel = resultInput.placeholder = '填写实际结果或失败原因'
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
  modal('核实操作结果', form)
}
