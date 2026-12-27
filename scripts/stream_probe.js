async timingsOnly => {
  const root = document.querySelector('#transcript');
  const msg = () => root.querySelectorAll('.assistant');
  const raf = () => new Promise(requestAnimationFrame);
  const wait = async fn=>{
    const start=performance.now();
    while(!fn()) {if(performance.now()-start>12000)throw Error('render timeout');await raf();}
  };
  await wait(()=>msg().length===25 && !root.querySelector('.assistant.streaming'));
  const history=performance.now()-historyStart;
  if (![...msg()].every(m=>m.textContent.trimEnd().endsWith('END')))
    throw Error('history mismatch');
  const stats={history_ms:Math.round(history)};
  const pct=(values,p)=>Math.round([...values].sort((a,b)=>a-b)[Math.ceil(values.length*p)-1]);
  for(const [name,chunk] of [['plain','Hello world '],['markdown','**test** ']]) {
    const prev=msg().length, starts=[], lags=[], gaps=[];
    let last=0, seen=0, done=false;
    const watch=async()=>{
      while(!done){
        await raf();
        if(msg().length<=prev) continue;
        const count=(root.lastElementChild.textContent.match(name==='plain'?/world/g:/test/g)||[]).length;
        if(count>seen){
          const now=performance.now();
          if(last)gaps.push(now-last);
          last=now;
          while(seen<count)lags.push(now-starts[seen++]);
        }
      }
    };
    const observer=watch();
    for(let i=0;i<60;i++){
      starts.push(performance.now());
      send('message_delta',chunk);
      await new Promise(resolve=>setTimeout(resolve,23));
    }
    await new Promise(resolve=>setTimeout(resolve,100));
    const visible=seen;
    send('message_done');
    await wait(()=>seen===60 && !root.querySelector('.assistant.streaming'));
    done=true;
    await observer;
    if(!visible || !gaps.length || lags.length!==60)
      throw Error(name+' stream did not update progressively');
    stats[name]={visible_before_done:visible,lag_p50:pct(lags,.5),lag_p95:pct(lags,.95),
      max_gap_ms:gaps.length?Math.round(Math.max(...gaps)):null};
  }
  const start=performance.now();
  send('message_delta','burst '.repeat(8192)+'DONE');
  send('message_done');
  await wait(()=>root.lastElementChild.textContent.trimEnd().endsWith('DONE') &&
             !root.querySelector('.assistant.streaming'));
  stats.burst_ms=Math.round(performance.now()-start);
  const count=12000;
  const replay=prepareReplay(count);
  const replayBase=msg().length;
  let mutations=0;
  const observer=new MutationObserver(changes=>{mutations+=changes.length;});
  observer.observe(root,{childList:true,subtree:true,characterData:true});
  const replayStart=performance.now();
  replay();
  await wait(()=>msg().length===replayBase+1 && !root.querySelector('.streaming'));
  stats.replay_ms=Math.round(performance.now()-replayStart);
  observer.disconnect();
  stats.replay_mutations=mutations;
  if(root.querySelector('.thought-body')?.textContent!=='ab🦀'.repeat(count) ||
     root.lastElementChild.textContent.trimEnd()!=='cdé'.repeat(count))throw Error('replay corrupted');
  if(timingsOnly)return stats;
  if(mutations>count/2)throw Error('unbatched DOM replay');
  const fades=()=>Array.from({length:6},(_,i)=>CSS.highlights?.get('forge-'+i))
    .flatMap(level=>level?[...level]:[]);
  const canFade=globalThis.Highlight && globalThis.StaticRange && CSS.highlights &&
    !matchMedia('(prefers-reduced-motion: reduce), (forced-colors: active)').matches;
  if(fades().length)throw Error('replay left active highlights');
  if(canFade){
    const fade=forgeTextFade(), text=root.lastElementChild.querySelector('p').firstChild;
    const offset=text.length-32;
    let now=0;
    for(let i=0;i<32;i++){
      fade.frame(now,text,offset+i);
      if(fades().length!==Math.min(i+1,12))throw Error('unexpected highlight count');
      now+=4;
    }
    for(let i=0;i<12;i++){
      now+=i%2?17:34;
      fade.frame(now,text,offset);
    }
    if(fades().length || fade.frame(now+100,text,offset))throw Error('slow frame fallback');
    if(!fade.frame(now+2100,text,offset) || fade.frame(now+2200,null,0) || fades().length)
      throw Error('highlight recovery or expiry');
  }
  const pace=async (type,node,task)=>{
    const chunk='a test with spaces and é🙂 '.repeat(8);
    const samples=[];
    let peak=0;
    let expected=node.textContent.trimEnd();
    for(let i=0;i<4;i++){
      send(type+'_delta',chunk);
      expected+=chunk;
      const start=performance.now();
      do {
        await raf();
        const current=node.textContent.trimEnd();
        const ranges=fades();
        peak=Math.max(peak,ranges.length);
        for(const range of ranges){
          const text=range.startContainer;
          if(text!==range.endContainer || text!==node.querySelector('p')?.firstChild ||
             range.startOffset>=range.endOffset || range.endOffset>text.length)
            throw Error('invalid text highlight');
        }
        if(!expected.startsWith(current))throw Error(task+' corrupted a prefix');
        if(current!==samples.at(-1))samples.push(current);
      } while(performance.now()-start<200);
    }
    await wait(()=>node.textContent.trimEnd()===expected.trimEnd());
    if(samples.length<8)throw Error(task+' did not spread bursts over frames');
    if(peak>12 || !!peak!==!!(type==='message' && canFade))throw Error(task+' unexpected highlights');
    await wait(()=>!fades().length);
    send(type+'_delta','final');
    send(type+'_done');
    await wait(()=>!root.querySelector('.streaming'));
    if(fades().length)throw Error(task+' retained highlights after completion');
    if(node.textContent.trimEnd()!==expected+'final')throw Error(task+' lost the final fragment');
    return samples.length;
  };
  send('message_delta','Hello ');
  await wait(()=>root.lastElementChild.textContent.trimEnd()==='Hello');
  const plain=root.lastElementChild;
  send('message_delta','world.');
  await wait(()=>plain.textContent.trimEnd()==='Hello world.');
  stats.message_updates=await pace('message',plain,'answer');
  send('thought_delta','Ready.');
  await wait(()=>root.lastElementChild.querySelector('.thought-body')?.textContent==='Ready.');
  root.lastElementChild.open=true;
  stats.thought_updates=await pace('thought',root.lastElementChild.querySelector('.thought-body'),'reasoning');
  const mixed=['intro **bold** $x^2$\n\n','```rust\n','let x = 1;\n','```\n\n',
    '| a | b |\n|---|---|\n','| 1 | 2 |\n\n','finish'];
  const prev=msg().length;
  for(const chunk of mixed){send('message_delta',chunk);await raf();await raf();}
  send('message_done');
  await wait(()=>msg().length===prev+1 && !root.querySelector('.assistant.streaming'));
  const live=root.lastElementChild;
  if(!live.querySelector('math') || !live.querySelector('pre code') ||
      live.querySelectorAll('.tdx').length!==4) throw Error('invalid mixed response');
  send('message_delta',mixed.join(''));send('message_done');
  await wait(()=>msg().length===prev+2 && !root.querySelector('.assistant.streaming'));
  if(live.innerHTML!==root.lastElementChild.innerHTML) throw Error('stream/final mismatch');
  send('message_delta','body '.repeat(16000)+'**first**');
  await wait(()=>root.lastElementChild.querySelector('strong')?.textContent==='first');
  send('message_delta',' **last**');
  await wait(()=>root.lastElementChild.querySelector('strong:last-child')?.textContent==='last');
  send('message_done');
  await wait(()=>!root.querySelector('.assistant.streaming'));
  send('thought_delta','thought 🙂'.repeat(1024));
  send('thought_delta',' end');
  send('thought_done');
  send('tool_call',{id:'probe',title:'test',kind:'shell',status:'running'});
  const out=()=>root.querySelector('[data-id="probe"] .tool-out');
  const update=(content,status)=>send('tool_call_update',{id:'probe',content,status});
  update('hello');
  update('hello world');
  await wait(()=>out()?.textContent==='hello world');
  if(![...root.querySelectorAll('.thought-body')].at(-1)?.textContent.endsWith('🙂 end'))
    throw Error('reasoning mismatch');
  update('-removed\n+added');
  await wait(()=>out().classList.contains('diff'));
  const header='diff --git a/x b/x\n';
  update(header+'+++');
  await wait(()=>out().lastElementChild?.textContent==='+++');
  update(header+'+++ b/x\n@@ -1');
  await wait(()=>out().lastElementChild?.textContent==='@@ -1');
  const patch=header+'+++ b/x\n@@ -1 +1 @@\n-<old>\n\n'+'+<new>\n'.repeat(5000);
  update(patch);
  await wait(()=>out().textContent===patch);
  const card=out().closest('details');
  card.open=true;
  if(out().innerText!==patch || out().children.length>6 || out().querySelector('old,new') ||
     out().querySelector('.hunk')?.textContent!=='@@ -1 +1 @@\n' ||
     out().querySelector('.add')?.textContent!=='+<new>\n'.repeat(5000))
    throw Error('incorrect incremental diff');
  card.open=false;
  update('complete','ok');
  await wait(()=>out().textContent==='complete' && !out().classList.contains('diff'));
  send('tool_call',{id:'task',title:'subagent 1: Review',kind:'task',status:'running'});
  send('tool_call',{id:'task:1',title:'test',kind:'shell',status:'running'});
  await wait(()=>root.querySelector('[data-id="task:1"]'));
  const task=root.querySelector('[data-id="task"]');
  const label=task.querySelector(':scope > summary > .sa');
  const dot=task.querySelector(':scope > details > summary > .dot');
  if(label?.textContent!=='subagent' || task.querySelector(':scope > summary > .dot') || !dot ||
     getComputedStyle(label).color!==getComputedStyle(dot).backgroundColor ||
     getComputedStyle(label).animationName!==getComputedStyle(dot).animationName)
    throw Error('incorrect subagent indicator');
  send('tool_call_update',{id:'task:1',status:'ok'});
  send('tool_call_update',{id:'task',title:'subagent 1: Reviewed',status:'ok'});
  await wait(()=>task.dataset.status==='ok');
  if(getComputedStyle(label).color!==getComputedStyle(dot).backgroundColor ||
     getComputedStyle(label).animationName!=='none' || !dot.isConnected)
    throw Error('incorrect completed subagent indicator');
  send('tool_call',{id:'late',title:'Review',kind:'shell',status:'running'});
  send('tool_call_update',{id:'late',title:'subagent 2: Review'});
  send('tool_call',{id:'late:1',title:'test',kind:'shell',status:'running'});
  send('tool_call_update',{id:'late:1',status:'ok'});
  send('tool_call_update',{id:'late',status:'ok'});
  send('tool_call',{id:'late:2',title:'independent',kind:'shell',status:'ok'});
  await wait(()=>root.querySelector('[data-id="late:2"]'));
  const late=root.querySelector('[data-id="late"]');
  if(!late.querySelector(':scope > summary > .sa') ||
     !late.querySelector(':scope > [data-id="late:1"] > summary > .dot') ||
     late.querySelector('[data-id="late:2"]'))
    throw Error('incorrect subagent lifetime');
  fragmentedMessage('reconnect 🦀');
  await wait(()=>root.lastElementChild.textContent.trim()==='reconnect 🦀');
  const old=send, expected=sequence();
  window.dispatchEvent(new Event('online'));
  await wait(()=>old!==send);
  if(cursor!==expected)throw Error('wrong resume cursor');
  send('message_delta',' continued');
  send('message_done');
  await wait(()=>root.lastElementChild.textContent.trim()==='reconnect 🦀 continued' &&
    !root.querySelector('.assistant.streaming'));
  send('message_delta','partial **answer**');
  send('error',{message:'provider offline'});
  await wait(()=>root.lastElementChild.classList.contains('error'));
  if(root.lastElementChild.textContent!=='provider offline' ||
     root.lastElementChild.previousElementSibling.querySelector('strong')?.textContent!=='answer')
    throw Error('partial answer lost on error');
  const before=intervalCount();
  for(let i=0;i<20;i++) {
    const previous=send;
    window.dispatchEvent(new Event('online'));
    await wait(()=>previous!==send);
    if(cursor!==sequence())throw Error('reconnect skipped events');
  }
  send('permission_request',{req_id:'r1',tool_call_id:'probe',title:'Test',
    options:[{id:'yes',name:'Allow',kind:'allow_once'}]});
  const option=()=>document.querySelector('#perm-opts button');
  await wait(()=>option());
  option().click();
  await wait(()=>window.completeReply);
  document.dispatchEvent(new KeyboardEvent('keydown',{key:'Escape'}));
  await raf();
  if(replies.length!==1 || replies[0].option_id!=='yes')throw Error('duplicate permission reply');
  completeReply();
  await wait(()=>!option());
  await raf();
  if(intervalCount()>before)throw Error('retained request timers');
  stats.reconnects=20;
  const previous=send;
  window.failStream=true;
  window.dispatchEvent(new Event('online'));
  const button=document.querySelector('#send-btn');
  await wait(()=>button.disabled);
  await wait(()=>previous!==send && !button.disabled);
  const oldHistory=historyStart;
  skipEvent();
  send('message_delta','invalid sequence');
  await wait(()=>historyStart!==oldHistory && msg().length===25 && cursor===sequence());
  if(root.textContent.includes('invalid sequence') || root.querySelector('.streaming'))
    throw Error('gap recovery failed');
  stats.recovered_gap=true;
  const view=document.querySelector('#messages');
  window.rowStart=sequence()+1;
  const fill=320-root.childElementCount;
  for(let i=0;i<fill;i++)send('system_notice','row '+i);
  await wait(()=>root.childElementCount===320);
  const anchor=root.children[300];
  view.scrollTop=anchor.offsetTop-100;
  await raf();await raf();
  const top=anchor.getBoundingClientRect().top;
  const checkAnchor=()=>{
    if(!anchor.isConnected||Math.abs(anchor.getBoundingClientRect().top-top)>2)
      throw Error('history moved the reading position');
  };
  send('system_notice','row '+fill);
  const older=()=>root.querySelector('.older-history');
  await wait(()=>older());
  await raf();checkAnchor();
  if(root.childElementCount!==162)throw Error('wrong history trim boundary');
  send('tool_call',{id:'ongoing',kind:'task',title:'subagent 1: Task',status:'running'});
  await wait(()=>root.querySelector('[data-id="ongoing"]'));
  const ongoing=root.lastElementChild;
  older().click();
  await wait(()=>root.childElementCount===213);
  await raf();checkAnchor();
  if(![...root.children].slice(1,-1).every((node,i)=>node.textContent==='row '+(fill-210+i)))
    throw Error('history pagination gap or duplicate');
  send('tool_call',{id:'ongoing:1',kind:'shell',title:'test',status:'ok'});
  send('tool_call_update',{id:'ongoing',status:'ok'});
  await wait(()=>ongoing.dataset.status==='ok');
  if(!ongoing.isConnected || !ongoing.querySelector('[data-id="ongoing:1"]'))
    throw Error('history pagination split an active subagent');
  stats.restored_rows=50;
  documentReplay();
  await wait(()=>root.lastElementChild.textContent.includes('file8'));
  const docs=[...root.querySelectorAll('.user')].slice(-9);
  if(docs.length!==9 || !docs.every((item,i)=>item.querySelectorAll('.doc-status').length===1 &&
    !item.querySelector('b') && item.textContent.includes('continue\n\n[document: <b>file'+i+'</b>.md]') &&
    !item.textContent.includes('PRIVATE BODY')))throw Error('document replay mismatch');
  stats.replayed_documents=docs.length;
  return stats;
}
