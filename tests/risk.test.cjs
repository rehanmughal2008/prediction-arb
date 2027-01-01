const test=require('node:test');
const assert=require('node:assert/strict');
const {summarize,score}=require('../scripts/score-risk.cjs');
test('calibration excludes labels unavailable at the split',()=>{
 const samples=new Map(),labels=new Map();
 for(let i=0;i<100;i++){
 samples.set(i,{id:i,arm:'x',at:i*100,end:i*100+10,qty:1,cost:900000,yes:true,score:0.9});
 labels.set(i,{yes:true,time:i<10?10001:i*100+20});
 }
 const g=summarize(samples,labels).x;
 assert.equal(g.calibration.train,60);
 assert.equal(g.calibration.test,30);
 assert.equal(g.indicativeNetUSD,10);
});
test('duplicate signals, missing outcomes and losing settlements',async t=>{
 const fs=require('node:fs'),path=require('node:path'),os=require('node:os');
 const d=fs.mkdtempSync(path.join(os.tmpdir(),'arb-score-'));
 t.after(()=>fs.rmSync(d,{recursive:true,force:true}));
 const f=path.join(d,'test.gz');
 const a={stage:0,asset:'ETH',poly:'a',status:'DISCOVERED',risk_v1:{at:1,end:10,score:0.9},side:'NO',qty:1,cost_micro:900000,fee_micro:10000};
 const rows=[{bonds:[a,a,{...a,poly:'b'}]},{kind:'settlement',market_id:'a',outcome_yes:true,ts_ms:11000}];
 fs.writeFileSync(f,require('node:zlib').gzipSync(rows.map(x=>JSON.stringify(x)).join('\n')));
 const r=await score([f]);
 const g=r.groups['bond-filtered'];
 assert.equal(g.indicativeNetUSD,-0.91);
 assert.equal(g.finalized,1);assert.equal(g.unresolved,1);
 assert.equal(g.calibration,null);
});
