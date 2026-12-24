import test from 'node:test'
import assert from 'node:assert/strict'
import { Conversation } from './events.mjs'
import * as timeline from './timeline.mjs'

const task = (id, time, status) => ({
  id, sessionId: 's' + id, title: '同名任务', modified: new Date(time).toISOString(), status,
})

test('interleaved tools stay on their own card without mutating model history', () => {
  const feed = new timeline.TaskFeed()
  const chats = new Map()
  const rows = [{kind:'user', time:10}, {kind:'text', time:20}, {kind:'user', time:40}]
  const tasks = [task('a', 15, 'running'), task('b', 30, 'running')]
  for (const t of tasks) {
    const chat = new Conversation()
    chats.set(t.sessionId, {chat, busy:true})
    chat.event('step_start', {turn:1, step:2, status:'running'})
    chat.event('tool_execution_start', {toolName:'read_' + t.id, toolCallId:'same'})
  }
  const view = feed.merge(rows,tasks,chats,50)
  assert.deepEqual(view.map(r=>r.id || r.kind), ['user','text','a','b','user'])
  assert.equal(rows.length,3)
  assert.match(view[2].detail,/read_a/)
  assert.match(view[3].detail,/read_b/)
  const b=chats.get('sb').chat
  b.event('approval_required',{tool_call_id:'same', approval_id:'x', tool_name:'read_b'})
  const next=feed.merge(rows,tasks,chats,51)
  assert.equal(next[2],view[2])
  assert.equal(next[3].status,'approval')
  assert.equal(next[2].status,'running')
  assert.equal(next[3].step,2)
})

test('progress survives a step change without copying tool arguments, results or thinking', () => {
  const feed = new timeline.TaskFeed()
  const chat = new Conversation()
  const chats = new Map([['sa',{chat,busy:true}]])
  const tasks = [task('a',100,'running')]
  const rows = [{kind:'user',time:50}]
  chat.add('user',{text:'previous'})
  chat.add('tool',{name:'older',state:'done'})
  chat.add('user',{text:'this turn'})
  chat.event('step_start',{step:1,turn:2,status:'running'})
  chat.event('tool_execution_start',{toolCallId:'id',toolName:'read',args:{path:'secret'}})
  const view = feed.merge(rows,tasks,chats,101)
  chat.event('tool_execution_end',{toolCallId:'id',toolName:'read',result:{content:'secret'}})
  chat.event('step_start',{step:2,turn:2,status:'running'})
  chat.add('thinking',{text:'secret'})
  chat.event('tool_execution_start',{toolCallId:'next',toolName:'search'})
  const updated = feed.merge(rows,tasks,chats,102)
  assert.deepEqual(updated.at(-1).tools, [{name:'read',state:'done'},{name:'search',state:'running'}])
  assert.doesNotMatch(JSON.stringify(updated.at(-1)),/secret|older/)
  assert.equal(updated, view, 'stream deltas should not rebuild the main timeline')
})

test('old summaries collapse but active or actionable tasks remain visible', () => {
  const feed = new timeline.TaskFeed()
  const tasks = ['completed','running','failed','paused','incomplete','interrupted'].map((s,i)=>task(String(i),10,s))
  const rows=feed.merge([],tasks,new Map(),48*3600000)
  assert.deepEqual(rows.filter(r=>r.folded).map(r=>r.id),['0'])
  assert.equal(feed.merge([],tasks.slice(1),new Map(),48*3600000).length,5)
  assert.equal(feed.merge([],tasks.slice(0,1),new Map(),100)[0].folded,false)
})

test('long streams show fresh progress and retain a bounded result after leaving the live set', () => {
  const feed = new timeline.TaskFeed()
  const chat = new Conversation()
  const session = {id:'sa', chat, busy:true}
  const tasks = [{...task('a',100,'running'), preview:'first user prompt'}]
  const sessions = new Map([['sa',session]])
  chat.add('user',{text:'start'})
  const text = chat.add('text',{text:'a'.repeat(400)+'stream tail',live:true})
  assert.match(feed.merge([],tasks,sessions,100)[0].detail, /stream tail/)
  text.live = false
  text.text = 'final answer ' + 'b'.repeat(500)
  session.busy = false
  chat.run = {status:'completed',step:2}
  feed.finish(session)
  tasks[0].status = 'completed'
  const completed = feed.merge([],tasks,new Map(),200)[0]
  assert.match(completed.detail,/final answer/)
  assert.ok(completed.detail.length <= 180)
  session.busy = true
  chat.add('user',{text:'a fresh instruction'})
  assert.equal(feed.merge([],tasks,sessions,300)[0].detail,'a fresh instruction')
})

test('tasks flagged with server needsReview stay actionable in review state after leaving live set', () => {
  const feed = new timeline.TaskFeed()
  const uncertain = { ...task('u1', 10, 'failed'), needsReview: true }
  const rows = feed.merge([], [uncertain], new Map(), 48 * 3600000)
  assert.equal(rows[0].status, 'review')
  assert.equal(rows[0].folded, false)
})
