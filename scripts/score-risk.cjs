'use strict';
// Offline only. Supply scan JSONL and random-open shadow JSONL (plain or compressed).
const fs = require('node:fs');
const readline = require('node:readline');
const { createGunzip } = require('node:zlib');

async function* lines(file) {
  let input = fs.createReadStream(file);
  if (file.endsWith('.gz')) {
    const unzip = createGunzip();
    input.on('error', e => unzip.destroy(e));
    input = input.pipe(unzip);
  }
  if (file.endsWith('.tar.gz')) {
    // Rotated simulator archives contain one regular file.
    const blocks = [];
    for await (const b of input) blocks.push(b);
    const buf = Buffer.concat(blocks);
    const size = parseInt(buf.toString('ascii',124,135),8);
    if (!Number.isSafeInteger(size) || size+512>buf.length) throw Error('Bad archive '+file);
    yield* buf.toString('utf8',512,512+size).split('\n');
  } else {
    yield* readline.createInterface({input,crlfDelay:Infinity});
  }
}

function summarize(samples, labels) {
  const groups = {};
  for (const s of samples.values()) {
    const g = groups[s.arm] ??= {unresolved:0, rows:[]};
    const label = labels.get(s.id);
    if (!label || label.time<s.end || s.at>=s.end) {g.unresolved++;continue;}
    g.rows.push({...s, known:label.time, y:Number(label.yes===s.yes)});
  }
  for (const g of Object.values(groups)) {
    const rows = g.rows.sort((a,b)=>a.at-b.at);
    delete g.rows;
    g.finalized=rows.length;
    g.wins=rows.filter(r=>r.y).length;
    g.indicativeNetUSD=rows.reduce((sum,r)=>sum+r.y*r.qty*1e6-r.cost,0)/1e6;
    // Frozen chronological split. Fit only on outcomes known before validation.
    // Same asset/time on both venues may be correlated. Never count repeats per market.
    const cutoff=rows[Math.floor(rows.length*0.7)]?.at;
    const train=rows.filter(r=>r.known<cutoff && Number.isFinite(r.score));
    const test=rows.filter(r=>r.at>=cutoff && Number.isFinite(r.score));
    g.calibration=null;
    if(train.length<50 || test.length<20) continue;
    const bins = Array.from({length:10},()=>({n:0,w:0}));
    const bin=r=>bins[Math.min(9,Math.floor(r.score*10))];
    for(const r of train) {bin(r).n++;bin(r).w+=r.y;}
    const brier=fn=>test.reduce((sum,r)=>sum+(fn(r)-r.y)**2,0)/test.length;
    const rate=train.reduce((s,r)=>s+r.y,0)/train.length;
    g.calibration={cutoff,train:train.length,test:test.length,
      baselineBrier:brier(()=>rate),rawBrier:brier(r=>r.score),
      calibratedBrier:brier(r=>(bin(r).w+10*rate)/(bin(r).n+10))};
  }
  return groups;
}

async function score(files) {
  const samples=new Map(), labels=new Map();
  let dropped=0,prints=0;
  for(const file of files) for await(const line of lines(file)) {
    if(!line.trim()) continue;
    const row=JSON.parse(line);
    if(row.kind==='settlement' && typeof row.outcome_yes==='boolean' && Number.isFinite(row.ts_ms)) {
      const old=labels.get(row.market_id);
      if(old && old.yes!==row.outcome_yes) throw Error('Conflicting settlement '+row.market_id);
      labels.set(row.market_id,{time:Math.min(old?.time??Infinity,row.ts_ms/1000),yes:row.outcome_yes});
    }
    prints+=row.trade_prints?.events?.length??0;
    dropped+=row.trade_prints?.dropped??0;
    for(const r of [...(row.bonds??[]),...(row.leads??[])]) {
      const bond=r.stage===0 && r.risk_v1;
      if(!bond && r.status!=='IMPULSE_SHADOW') continue;
      const id=bond?r.poly:r.market_id;
      const {at,end}=bond||r;
      const cost=r.cost_micro+r.fee_micro;
      if(!id || ![at,end,cost,r.qty].every(Number.isSafeInteger) || r.qty<=0 || cost<0 ||
         !['YES','NO'].includes(r.side)) throw Error('Invalid candidate '+id);
      const arms=bond?[r.asset==='HYPE'?'HYPE-shadow':'bond-baseline']:['lead-'+r.threshold_bps];
      if(bond && r.status==='DISCOVERED') arms.push('bond-filtered');
      for(const arm of arms) {
        const key=arm+'|'+id;
        if(!samples.has(key)||samples.get(key).at>at)
          samples.set(key,{arm,id,at,end,cost,qty:r.qty,yes:r.side==='YES',score:bond?.score});
      }
    }
  }
  return {prints,dropped,groups:summarize(samples,labels)};
}
module.exports={score,summarize};
if(require.main===module) {
  const files=process.argv.slice(2);
  if(!files.length) throw Error('Provide scan and shadow JSONL, .gz or .tar.gz paths');
  score(files).then(r=>console.log(JSON.stringify(r,null,2))).catch(e=>{console.error(e.message);process.exitCode=1;});
}
