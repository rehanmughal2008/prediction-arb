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
