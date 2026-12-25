import { $, button, el, icon } from './dom.mjs'
import { dismissToast, toast } from './view.mjs'

export const permissionModes = [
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
]

export const normalizePermMode = id => (id === 'strict' ? 'strict' : 'default')
export const permissionModeMeta = id => permissionModes.find(m => m.id === normalizePermMode(id)) || permissionModes[0]

const effortOptions = [
  { id: 'off', label: '即时' },
  { id: 'low', label: '轻度' },
  { id: 'medium', label: '中' },
  { id: 'high', label: '高' },
  { id: 'xhigh', label: '极高' },
]

export function createSettingsModal({
  dialog, request, workspace, buildSegmented, buildSwitch,
  getState, onPermissionChange, onPrefsChange, onProvidersChanged,
}) {
  let editingProviderId = null
  let addingProvider = false

  function renderPolicyList(activeMode, onPick) {
    const list = el('div', 'policyList')
    for (const mode of permissionModes) {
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

  function renderProviderForm(existing, onDone, onCancel) {
    const form = el('form', 'providerForm')
    const fieldRow = (label, input) => {
      const wrap = el('label', 'providerField')
      wrap.append(el('span', '', label), input)
      return wrap
    }
    const idInput = el('input')
    idInput.value = existing?.id || ''
    idInput.placeholder = '例如 deepseek-fast 或 openai-main'
    idInput.required = true
    idInput.disabled = Boolean(existing)

    const nameInput = el('input')
    nameInput.value = existing?.name || ''
    nameInput.placeholder = '显示名称，例如 DeepSeek Chat'

    const providerSel = el('select')
    for (const [v, lbl] of [
      ['deepseek', 'DeepSeek'],
      ['openai', 'OpenAI / 兼容接口'],
      ['anthropic', 'Anthropic'],
      ['google', 'Google Gemini'],
      ['openrouter', 'OpenRouter'],
      ['ollama', 'Ollama (本地)'],
    ]) providerSel.add(new Option(lbl, v))
    providerSel.value = existing?.provider || 'deepseek'

    const apiSel = el('select')
    for (const [v, lbl] of [
      ['anthropic-messages', 'Anthropic Messages'],
      ['openai-completions', 'OpenAI Chat Completions'],
      ['openai-responses', 'OpenAI Responses'],
      ['google-generative-ai', 'Google Generative AI'],
    ]) apiSel.add(new Option(lbl, v))
    apiSel.value = existing?.api || 'anthropic-messages'

    const modelInput = el('input')
    modelInput.value = existing?.model || ''
    modelInput.placeholder = '模型 ID，例如 deepseek-chat / gpt-4o-mini'
    modelInput.required = true

    const baseUrlInput = el('input')
    baseUrlInput.value = existing?.baseUrl || ''
    baseUrlInput.placeholder = '接口地址（留空使用默认）'

    const keyModeSel = el('select')
    keyModeSel.add(new Option('环境变量引用（推荐）', 'env'))
    keyModeSel.add(new Option('直接保存密钥', 'literal'))
    keyModeSel.add(new Option('无需密钥（如本地模型）', 'none'))
    keyModeSel.value = existing?.keyMode || 'env'

    const envKeyInput = el('input')
    envKeyInput.value = existing?.envKey || ''
    envKeyInput.placeholder = '环境变量名，例如 DEEPSEEK_API_KEY'

    const apiKeyInput = el('input')
    apiKeyInput.type = 'password'
    apiKeyInput.placeholder = existing?.keyConfigured ? '留空保持当前已保存密钥不变' : '输入 API Key'

    const envRow = fieldRow('环境变量名', envKeyInput)
    const keyRow = fieldRow('API 密钥', apiKeyInput)
    const syncKeyRows = () => {
      envRow.hidden = keyModeSel.value !== 'env'
      keyRow.hidden = keyModeSel.value !== 'literal'
    }
    keyModeSel.onchange = syncKeyRows
    syncKeyRows()

    const grid = el('div', 'providerFormGrid')
    grid.append(
      fieldRow('配置标识 ID', idInput),
      fieldRow('显示名称', nameInput),
      fieldRow('服务商', providerSel),
      fieldRow('接口协议', apiSel),
      fieldRow('模型 ID', modelInput),
      fieldRow('Base URL', baseUrlInput),
      fieldRow('密钥方式', keyModeSel),
      envRow,
      keyRow,
    )

    const actions = el('div', 'providerFormActions')
    const saveBtn = button(existing ? '保存配置' : '添加配置', null, 'btnPrimary')
    saveBtn.type = 'submit'
    const cancelBtn = button('取消', onCancel, 'secondaryBtn')
    cancelBtn.type = 'button'
    actions.append(cancelBtn, saveBtn)

    form.append(grid, actions)
    form.onsubmit = async e => {
      e.preventDefault()
      const id = idInput.value.trim()
      const model = modelInput.value.trim()
      if (!id || !model) return
      saveBtn.disabled = true
      try {
        const body = {
          name: nameInput.value.trim() || id,
          provider: providerSel.value,
          api: apiSel.value,
          baseUrl: baseUrlInput.value.trim(),
          model,
          keyMode: keyModeSel.value,
          ...(keyModeSel.value === 'env' ? { envKey: envKeyInput.value.trim() } : {}),
          ...(keyModeSel.value === 'literal' && apiKeyInput.value.trim() ? { apiKey: apiKeyInput.value.trim() } : {}),
        }
        const snap = await request('/providers/' + encodeURIComponent(id), body, undefined, 'PUT')
        onProvidersChanged(snap)
        toast(existing ? `已更新模型配置「${body.name}」` : `已添加模型配置「${body.name}」`)
        onDone()
      } catch (err) {
        toast(err.message)
      } finally {
        saveBtn.disabled = false
      }
    }
    return form
  }

  return function openSettings(activeTab = 'general') {
    dismissToast()
    editingProviderId = null
    addingProvider = false
    dialog.classList.add('settingsModal')
    $('dialog h2').textContent = '设置'

    const shell = el('div', 'settingsShell')
    const nav = el('nav', 'settingsNav')
    const content = el('div', 'settingsContent')

    const tabs = [
      { id: 'general', label: '通用与安全', glyph: 'sliders' },
      { id: 'models', label: '模型配置', glyph: 'atom' },
      { id: 'memory', label: '长期记忆', glyph: 'memory' },
    ]
    if (!tabs.some(t => t.id === activeTab)) activeTab = 'general'

    async function renderTab(tabId) {
      activeTab = tabId
      for (const btn of nav.querySelectorAll('button')) {
        btn.classList.toggle('active', btn.dataset.tab === tabId)
      }
      content.replaceChildren()
      const st = getState()

      if (tabId === 'general') {
        const card = el('div', 'settingsCard')

        const rowEffort = el('div', 'settingsRow')
        const copyEffort = el('div', 'settingsRowCopy')
        copyEffort.append(
          el('strong', '', '思考强度'),
          el('small', '', '新会话默认使用的推理深度；低强度响应更快，高强度更适合复杂规划。'),
        )
        const curEffort = effortOptions.some(o => o.id === st.level) ? st.level : 'high'
        rowEffort.append(copyEffort, buildSegmented(effortOptions, curEffort, next => {
          onPrefsChange({ level: next })
          renderTab('general')
        }))

        const rowCollapse = el('div', 'settingsRow')
        const copyCollapse = el('div', 'settingsRowCopy')
        copyCollapse.append(
          el('strong', '', '自动折叠执行过程'),
          el('small', '', '默认将思考与工具调用折叠为单行摘要，点击可按需展开明细。'),
        )
        rowCollapse.append(copyCollapse, buildSwitch(st.collapseActivity, next => {
          onPrefsChange({ collapseActivity: next })
          renderTab('general')
        }, '自动折叠执行过程'))

        const rowUi = el('div', 'settingsRow')
        const copyUi = el('div', 'settingsRowCopy')
        copyUi.append(
          el('strong', '', '交互式回答（OpenBlocks UI）'),
          el('small', '', '启用沙箱化交互图表与参数试算块；关闭后仅显示标准 Markdown。'),
        )
        rowUi.append(copyUi, buildSwitch(st.enableUiPref, next => {
          onPrefsChange({ enableUiPref: next })
          renderTab('general')
        }, '交互式回答（OpenBlocks UI）'))

        const rowAdv = el('div', 'settingsRow')
        const copyAdv = el('div', 'settingsRowCopy')
        copyAdv.append(
          el('strong', '', '高级可视化沙箱（可选）'),
          el('small', '', '允许在隔离无网络沙箱中渲染流程图、饼图等 html-widget 块，支持导出。'),
        )
        rowAdv.append(copyAdv, buildSwitch(st.advancedUiPref, next => {
          onPrefsChange({ advancedUiPref: next })
          renderTab('general')
        }, '高级可视化沙箱（可选）'))

        card.append(workspace.appearance(), rowEffort, rowCollapse, rowUi, rowAdv)

        const activeMode = st.current?.id ? normalizePermMode(st.current.permissionMode || st.permissionMode) : st.permissionMode
        content.append(
          el('div', 'settingsSectionHead', '通用与外观'),
          card,
          el('div', 'settingsSectionHead', '确认偏好'),
          el('p', 'settingsDesc', '基础能力采用流畅白名单；破坏性命令、工作区外修改及读取敏感数据后的外发始终拦截确认。'),
          renderPolicyList(activeMode, id => onPermissionChange(id, () => renderTab('general'))),
        )
        return
      }

      if (tabId === 'models') {
        let snap = st.providerState
        if (!snap) {
          content.append(el('p', 'empty', '正在加载模型配置…'))
          try {
            snap = await request('/providers')
            onProvidersChanged(snap)
          } catch (err) {
            content.replaceChildren(el('p', 'empty', '无法加载模型配置：' + err.message))
            return
          }
          if (activeTab !== 'models') return
          content.replaceChildren()
        }

        const providers = Array.isArray(snap.providers) ? snap.providers : []
        const headRow = el('div', 'modelSectionHead')
        headRow.append(
          el('div', 'settingsSectionHead', '主力模型（必填）'),
          button('+ 添加配置', () => {
            addingProvider = !addingProvider
            editingProviderId = null
            renderTab('models')
          }, 'secondaryBtn'),
        )
        content.append(
          headRow,
          el('p', 'settingsDesc', `当前生效：${snap.activeModel || st.health.model || '未配置'}（${snap.activeProvider || st.health.provider || '默认'}）。单模型即可完整运行所有功能。`),
        )

        if (addingProvider) {
          content.append(renderProviderForm(null, () => {
            addingProvider = false
            renderTab('models')
          }, () => {
            addingProvider = false
            renderTab('models')
          }))
        }

        const list = el('div', 'providerList')
        if (!providers.length) {
          list.append(el('p', 'empty', '尚未配置自定义模型服务商，当前使用环境变量或启动参数默认模型。'))
        } else {
          for (const p of providers) {
            const card = el('div', 'providerRow' + (p.active ? ' active' : ''))
            card.dataset.providerId = p.id
            const info = el('div', 'providerInfo')
            const titleLine = el('div', 'providerTitleLine')
            titleLine.append(el('strong', '', p.name || p.id))
            if (p.active) titleLine.append(el('span', 'connectorBadge ok', '主力'))
            if (snap.fastId === p.id) titleLine.append(el('span', 'connectorBadge', '快模型'))
            if (snap.strongId === p.id) titleLine.append(el('span', 'connectorBadge sensitive', '顾问'))
            const sub = [p.model, p.provider, p.keyConfigured ? (p.keyMode === 'env' ? `$${p.envKey}` : p.keyPreview || '已配置密钥') : '未配置密钥'].filter(Boolean).join(' · ')
            info.append(titleLine, el('small', '', sub))

            const btns = el('div', 'providerBtns')
            if (!p.active) {
              btns.append(button('设为主力', async () => {
                try {
                  const next = await request('/providers/active', { id: p.id }, undefined, 'PUT')
                  onProvidersChanged(next)
                  toast(`已切换主力模型为「${p.model}」`)
                  renderTab('models')
                } catch (err) { toast(err.message) }
              }, 'secondaryBtn'))
            }
            btns.append(button('编辑', () => {
              editingProviderId = editingProviderId === p.id ? null : p.id
              addingProvider = false
              renderTab('models')
            }, 'ruleDelBtn'))
            if (!p.active) {
              btns.append(button('删除', async () => {
                try {
                  const next = await request('/providers/' + encodeURIComponent(p.id), undefined, undefined, 'DELETE')
                  onProvidersChanged(next)
                  toast(`已删除「${p.name || p.id}」`)
                  renderTab('models')
                } catch (err) { toast(err.message) }
              }, 'ruleDelBtn'))
            }
            card.append(info, btns)
            list.append(card)
            if (editingProviderId === p.id) {
              list.append(renderProviderForm(p, () => {
                editingProviderId = null
                renderTab('models')
              }, () => {
                editingProviderId = null
                renderTab('models')
              }))
            }
          }
        }
        content.append(list)

        // Collapsible Advanced 3-Slot Routing (Fast + Strong/Advisor)
        const adv = el('details', 'advancedRouter')
        adv.id = 'advancedRouter'
        adv.open = Boolean(snap.fastId || snap.strongId)
        const advSum = el('summary', '', '高级路由：快模型 / 顾问强模型（选填）')
        advSum.append(icon('chevron'))
        adv.append(advSum)

        const routerBody = el('div', 'routerBody')
        routerBody.append(el('p', 'settingsDesc', '不配置时全部默认跟随主力模型，零配置可用，且绝不跨厂商泄露数据。'))

        const makeSlot = (id, title, hint, currentVal, onSave) => {
          const box = el('label', 'routerSlot')
          box.append(el('strong', '', title), el('small', '', hint))
          const sel = el('select')
          sel.id = id
          sel.add(new Option('（默认跟随主力模型）', ''))
          for (const p of providers) {
            sel.add(new Option(`${p.name || p.id} · ${p.model}`, p.id))
          }
          sel.value = currentVal || ''
          sel.onchange = async () => {
            sel.disabled = true
            try {
              const next = await onSave(sel.value)
              onProvidersChanged(next)
              toast('模型路由已更新')
              renderTab('models')
            } catch (err) {
              toast(err.message)
              sel.value = currentVal || ''
            } finally {
              sel.disabled = false
            }
          }
          box.append(sel)
          return box
        }

        const grid = el('div', 'routerGrid')
        grid.append(
          makeSlot(
            'fastProviderSelect',
            '快模型（Fast）',
            '用于后台定时任务、上下文压缩、主题归类、长期记忆整理与只读 research 子代理。',
            snap.fastId,
            val => request('/providers/roles', { fastId: val }, undefined, 'PUT'),
          ),
          makeSlot(
            'strongProviderSelect',
            '顾问 / 强模型（Strong）',
            '用于主代理按需调用的 advisor 咨询工具，在不破坏主会话缓存的前提下把关复杂决策。',
            snap.strongId,
            val => request('/providers/roles', { strongId: val }, undefined, 'PUT'),
          ),
        )
        routerBody.append(grid)
        adv.append(routerBody)
        content.append(adv)
        return
      }

      if (tabId === 'memory') {
        content.append(
          el('div', 'settingsSectionHead', '长期记忆'),
          el('p', 'settingsDesc', '对话结束后会自动提炼偏好、习惯与关键事实，保存为本地可读的 Markdown 笔记并在新会话中自动参考。'),
        )
        if (st.health.memory_enabled === false) {
          content.append(el('p', 'empty', '当前未启用长期记忆（移除启动参数 --no-memory 即可开启）。'))
          return
        }

        const quickForm = el('form', 'memoryQuickAdd')
        const quickInput = el('input')
        quickInput.type = 'text'
        quickInput.maxLength = 300
        quickInput.placeholder = '告诉 XGbot 一条需要长期记住的偏好或事实，例如：回复优先使用中文，先给结论再展开'
        const quickBtn = button('记住', null, 'btnPrimary')
        quickBtn.type = 'submit'
        quickBtn.disabled = true
        quickInput.oninput = () => { quickBtn.disabled = !quickInput.value.trim() }
        quickForm.append(quickInput, quickBtn)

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
          const total = topics.length + inbox.length

          const parts = [`已记住 ${topics.length} 条`]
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
}
