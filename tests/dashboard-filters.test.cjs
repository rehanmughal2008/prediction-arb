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
  {id:1,strategy:'arb',closed:null,awaiting_settlement:false,current_net:1,estimated_net:99},
  {id:2,strategy:'arb',closed:null,awaiting_settlement:false,current_net:-1,estimated_net:1},
  {id:3,strategy:'bond',closed:null,awaiting_settlement:true,current_net:null,estimated_net:1},
  {id:4,strategy:'bond',closed:100,net:2,current_net:-10},
  {id:5,strategy:'arb',closed:101,net:-2,current_net:10},
  {id:6,strategy:'bond',closed:102,net:0},
  {id:7,closed:null,current_net:null,estimated_net:100},
  {id:8,strategy:'arb',closed:null,awaiting_settlement:true,current_net:-1},
];
const cases = [
  [[],[1,2,3,4,5,6,7,8]],
  [['open'],[1,2,7]], [['closed'],[4,5,6]], [['awaiting'],[3,8]],
  [['positive'],[1,4]], [['negative'],[2,5,8]],
  [['arb'],[1,2,5,7,8]], [['bond'],[3,4,6]], [['arb','bond'],[1,2,3,4,5,6,7,8]],
  [['bond','closed','positive'],[4]], [['arb','negative'],[2,5,8]],
  [['open','positive'],[1]], [['closed','negative'],[5]],
  [['open','awaiting','negative'],[2,8]], [['positive','negative'],[1,2,4,5,8]],
  [['awaiting','positive'],[]],
];
for (const [selected,expected] of cases) {
  test('paper filters: '+(selected.join(' + ')||'all'), () => {
    assert.deepEqual(Array.from(filter(trades,selected), t=>t.id), expected);
  });
}

test('shows five most recently closed trades, and keeps every open or awaiting trade', () => {
  const closed = Array.from({length: 15}, (_,i)=>({id:i+1,opened:i,closed:100+i,net:1}));
  const active = [{id:40,opened:1,closed:null}, {id:41,opened:0,closed:null,awaiting_settlement:true}];
  const data = [closed[10],...active,...closed.slice(0,10),...closed.slice(11)];
  const visible = Array.from(context.limitPaperTrades(data), t=>t.id);
  assert.deepEqual(visible,[40,41,15,14,13,12,11]);
  assert.equal(data.length,17);
});
test('applies the selected filter before the five-closed limit', () => {
  const rows=Array.from({length:24},(_,i)=>({id:i,closed:i+100,net:i%2?1:-1}));
  const matching=filter(rows,['positive']);
  assert.deepEqual(Array.from(context.limitPaperTrades(matching), t=>t.id),[23,21,19,17,15]);
});
test('does not cap open and pending positions at five', () => {
  const rows=Array.from({length:14},(_,i)=>({id:i,opened:i,closed:null,awaiting_settlement:i%2===0}));
  assert.equal(context.limitPaperTrades(rows).length,14);
});

test('paginated history only loads when expanded, preserves page on refresh, and resets for filters', async () => {
  const historyCode=html.match(/let historyPage=1,[\s\S]*?(?=function filterResearchRows\()/);
  assert.ok(historyCode);
  const elements=new Map();
  const get=id=>{
    if(!elements.has(id))elements.set(id,{
      open:false,options:[],value:'1',disabled:false,textContent:'',
      replaceChildren(){this.options=[]},append(option){this.options.push(option)}
    });
    return elements.get(id);
  };
  const requests=[];
  const all=Array.from({length:20},(_,i)=>({id:i+1,net:i%2?1:-1}));
  let filters=[],shown=[];
  const paper={history:[{time:123}]};
  const ctx=vm.createContext({
    $:get,selectedPaperFilters:()=>filters,el:(_,text)=>({textContent:text}),
    renderPaperRows:(_,rows)=>{shown=Array.from(rows,t=>t.id)},
    current:{paper},
    fetch:async url=>{
      requests.push(url);
      const q=new URL(url,'http://localhost').searchParams;
      const rows=all.filter(t=>!q.get('filters').includes('positive')||t.net>0);
      const pages=Math.max(1,Math.ceil(rows.length/10));
      const page=Math.min(pages,Number(q.get('page')));
      return {ok:true,json:async()=>({page,pages,total:rows.length,page_size:10,trades:rows.slice((page-1)*10,page*10)})};
    }
  });
  vm.runInContext(historyCode[0],ctx);
  await ctx.refreshPaperHistory(paper);
  assert.equal(requests.length,0);
  get('paper-history').open=true;
  await ctx.refreshPaperHistory(paper);
  assert.deepEqual(shown,[1,2,3,4,5,6,7,8,9,10]);
  assert.equal(get('paper-history-page').options.length,2);
  assert.equal(get('paper-history-prev').disabled,true);
  await ctx.goPaperHistoryPage(2);
  await new Promise(setImmediate);
  assert.deepEqual(shown,[11,12,13,14,15,16,17,18,19,20]);
  assert.equal(get('paper-history-page').value,'2');
  assert.equal(get('paper-history-next').disabled,true);
  await ctx.refreshPaperHistory(paper);
  assert.match(requests.at(-1),/page=2/);
  filters=['positive'];
  ctx.resetPaperHistoryPage();
  await ctx.refreshPaperHistory(paper);
  assert.deepEqual(shown,[2,4,6,8,10,12,14,16,18,20]);
  assert.equal(get('paper-history-page').value,'1');
  assert.equal(get('paper-history-next').disabled,true);
  assert.match(requests.at(-1),/page=1&filters=positive/);
});

test('state polling never overlaps, queues one follow-up refresh, and resumes after failure',async()=>{
  const code=html.match(/let updating=false,pendingUpdate=false; async function update\(\)[\s\S]*?(?=\r?\nasync function action)/);
  assert.ok(code);
  let finish, inFlight=0, maxInFlight=0, requests=0, rendered=0;
  const status={textContent:''};
  const context=vm.createContext({$:()=>status,render:()=>rendered++,fetch:()=>{requests++;inFlight++;maxInFlight=Math.max(maxInFlight,inFlight);return new Promise(resolve=>finish=v=>{inFlight--;resolve(v)})}});
  vm.runInContext(code[0],context);
  const first=context.update();
  await context.update();
  assert.equal(requests,1);
  finish({ok:true,json:async()=>({})});
  await new Promise(r=>setImmediate(r));
  assert.equal(requests,2);
  assert.equal(maxInFlight,1);
  finish({ok:true,json:async()=>({})});
  await first;
  assert.equal(rendered,2);
  const second=context.update();
  finish({ok:false});
  await second;
  assert.equal(status.textContent,'Dashboard disconnected');
  const third=context.update();
  finish({ok:true,json:async()=>({})});
  await third;
  assert.equal(requests,4);
  assert.equal(rendered,3);
  assert.equal(maxInFlight,1);
});
test('scan status prefers the active backoff interval over the base interval',()=>{
  assert.match(html,/l\.polling\?\.interval_secs\?\?s\.interval/);
});

test('incomplete marks never become portfolio P&L, including bonds',()=>{
 const snippet=html.slice(html.indexOf('const openRows='), html.indexOf("$('kalshi-cash').textContent", html.indexOf('const openRows=')));
 const nodes={};
 const run=trades=>{vm.runInNewContext(snippet,{p:{trades,locked:1},$:id=>nodes[id]??={},usdPrecise:String,usd:String,pct:String});return nodes['paper-open-pnl'].textContent};
 const a={closed:null,current_net:2,cost:10};
 const b={closed:null,strategy:'bond',estimated_net:10,current_net:null};
 assert.equal(run([a]),'+2');
 assert.ok(['-','—'].includes(run([a,b])));
 assert.match(nodes['paper-open-pnl-sub'].textContent,/1\/2 priced/);
 assert.ok(['-','—'].includes(run([b])));
});

test('chart timeframe filter slices 5m, 30m, 1h, 12h, 1d, 1w, 1mo, and all with carry-forward anchor', () => {
  const code = html.match(/const PAPER_CHART_RANGES=[\s\S]*?(?=function formatChartAxisTime\()/);
  assert.ok(code, 'filterPaperHistory helper exists');
  const ctx = vm.createContext({});
  vm.runInContext(code[0], ctx);
  const now = 5_000_000;
  const pts = [
    { time: now - 3_000_000, balance: 50, return_pct: 0 },
    { time: now - 700_000, balance: 52, return_pct: 4 },
    { time: now - 200_000, balance: 55, return_pct: 10 },
    { time: now - 50_000, balance: 58, return_pct: 16 },
    { time: now - 10_000, balance: 60, return_pct: 20 },
    { time: now - 2_000, balance: 61, return_pct: 22 },
    { time: now - 600, balance: 62, return_pct: 24 },
    { time: now - 120, balance: 63, return_pct: 26 },
  ];
  assert.equal(ctx.filterPaperHistory(pts, 'all', now).length, 8);
  assert.deepEqual(Array.from(ctx.filterPaperHistory(pts, '5m', now)).map(p => [p.time, p.balance]), [
    [now - 300, 62],
    [now - 120, 63],
  ]);
  assert.deepEqual(Array.from(ctx.filterPaperHistory(pts, '30m', now)).map(p => [p.time, p.balance]), [
    [now - 1800, 61],
    [now - 600, 62],
    [now - 120, 63],
  ]);
  assert.deepEqual(Array.from(ctx.filterPaperHistory(pts, '1h', now)).map(p => [p.time, p.balance]), [
    [now - 3600, 60],
    [now - 2000, 61],
    [now - 600, 62],
    [now - 120, 63],
  ]);
  assert.deepEqual(Array.from(ctx.filterPaperHistory(pts, '12h', now)).map(p => [p.time, p.balance]), [
    [now - 43200, 58],
    [now - 10000, 60],
    [now - 2000, 61],
    [now - 600, 62],
    [now - 120, 63],
  ]);
  assert.deepEqual(Array.from(ctx.filterPaperHistory(pts, '1d', now)).map(p => [p.time, p.balance]), [
    [now - 86400, 55],
    [now - 50000, 58],
    [now - 10000, 60],
    [now - 2000, 61],
    [now - 600, 62],
    [now - 120, 63],
  ]);
  assert.deepEqual(Array.from(ctx.filterPaperHistory(pts, '1w', now)).map(p => [p.time, p.balance]), [
    [now - 604800, 52],
    [now - 200000, 55],
    [now - 50000, 58],
    [now - 10000, 60],
    [now - 2000, 61],
    [now - 600, 62],
    [now - 120, 63],
  ]);
  assert.deepEqual(Array.from(ctx.filterPaperHistory(pts, '1mo', now)).map(p => [p.time, p.balance]), [
    [now - 2592000, 50],
    [now - 700000, 52],
    [now - 200000, 55],
    [now - 50000, 58],
    [now - 10000, 60],
    [now - 2000, 61],
    [now - 600, 62],
    [now - 120, 63],
  ]);
});
