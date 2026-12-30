const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const html = fs.readFileSync(path.join(__dirname, '..', 'src', 'dashboard.html'), 'utf8');
const helpers = html.match(/function paperTradeStatus\(t\)[\s\S]*?(?=function selectedPaperFilters\()/);
assert.ok(helpers, 'paper filter helpers exist');
const context = vm.createContext({});
vm.runInContext(helpers[0], context);
const filter = context.filterPaperTrades;
const trades = [
  {id:1,closed:null,awaiting_settlement:false,current_net:1,estimated_net:99},
  {id:2,closed:null,awaiting_settlement:false,current_net:-1,estimated_net:1},
  {id:3,closed:null,awaiting_settlement:true,current_net:null,estimated_net:1},
  {id:4,closed:100,net:2,current_net:-10},
  {id:5,closed:101,net:-2,current_net:10},
  {id:6,closed:102,net:0},
  {id:7,closed:null,current_net:null,estimated_net:100},
  {id:8,closed:null,awaiting_settlement:true,current_net:-1},
];
const cases = [
  [[],[1,2,3,4,5,6,7,8]],
  [['open'],[1,2,7]], [['closed'],[4,5,6]], [['awaiting'],[3,8]],
  [['positive'],[1,4]], [['negative'],[2,5,8]],
  [['open','positive'],[1]], [['closed','negative'],[5]],
  [['open','awaiting','negative'],[2,8]], [['positive','negative'],[1,2,4,5,8]],
  [['awaiting','positive'],[]],
];
for (const [selected,expected] of cases) {
  test('paper filters: '+(selected.join(' + ')||'all'), () => {
    assert.deepEqual(Array.from(filter(trades,selected), t=>t.id), expected);
  });
}

test('shows ten most recently closed trades, and keeps every open or awaiting trade', () => {
  const closed = Array.from({length: 15}, (_,i)=>({id:i+1,opened:i,closed:100+i,net:1}));
  const active = [{id:40,opened:1,closed:null}, {id:41,opened:0,closed:null,awaiting_settlement:true}];
  const data = [closed[10],...active,...closed.slice(0,10),...closed.slice(11)];
  const visible = Array.from(context.limitPaperTrades(data), t=>t.id);
  assert.deepEqual(visible,[40,41,15,14,13,12,11,10,9,8,7,6]);
  assert.equal(data.length,17);
});
test('applies the selected filter before the ten-closed limit', () => {
  const rows=Array.from({length:24},(_,i)=>({id:i,closed:i+100,net:i%2?1:-1}));
  const matching=filter(rows,['positive']);
  assert.deepEqual(Array.from(context.limitPaperTrades(matching), t=>t.id),[23,21,19,17,15,13,11,9,7,5]);
});
test('does not cap open and pending positions at ten', () => {
  const rows=Array.from({length:14},(_,i)=>({id:i,opened:i,closed:null,awaiting_settlement:i%2===0}));
  assert.equal(context.limitPaperTrades(rows).length,14);
});
