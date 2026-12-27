const real = window.fetch;
const intervals = new Set();
const schedule = window.setInterval.bind(window);
const cancel = window.clearInterval.bind(window);
window.setInterval = (...args) => {
  const id = schedule(...args);
  intervals.add(id);
  return id;
};
window.clearInterval = id => { intervals.delete(id); cancel(id); };
window.intervalCount = () => intervals.size;
window.replies = [];

const meta = {id:"demo", project:"bench", title:"probe", status:"idle",
              created_at:1, updated_at:1, last_seq:0, turns:0, access:"ask"};
let seq = 0;
const event = (type,text) => ({seq:++seq,ts:1,kind:typeof text==='object'?{type,...text}:{type,text}});
const encoder = new TextEncoder();
window.fetch = async (...args) => {
  const url = new URL(args[0].url || args[0], location.href);
  const path = url.pathname;
  if (!path.startsWith("/api/")) return real(...args);
  if (path.includes("/permission/")) {
    replies.push(await args[0].json());
    await new Promise(resolve => { window.completeReply = resolve; });
    return Response.json({});
  }
  if (path.endsWith("bootstrap")) {
    window.bootstrapStart ??= performance.now();
    return Response.json({version:"probe",data_dir:"",
      projects:[],sessions:[meta],commands:[],max_body_bytes:8388608,prompt_limits:{input_tokens:918080,attachment_tokens:350000}});
  }
  if (path.endsWith("history")) {
    if (url.searchParams.has("before")) {
      const before=Number(url.searchParams.get("before"));
      const events=Array.from({length:50},(_,i)=>({seq:before-50+i,ts:1,
        kind:{type:"system_notice",text:"row "+(before-50+i-window.rowStart)}}));
      return Response.json({events,through:before-1,before:before-50,instance:"probe",phase:"idle"});
    }
    const events = [];
    for (let i=0;i<(window.historyCount ?? 25);i++) {
      events.push(event("user_message","prompt "+i),
        event("message_delta",("Paragraph **bold** with $x^2$ and some text.\n\n").repeat(28)+ "END"),
        event("message_done"));
    }
    meta.last_seq=seq;
    window.historyStart=performance.now();
    return Response.json({events,through:seq,before:null,instance:"probe",phase:"idle"});
  }
  if (path.endsWith("events") && window.failStream) {
    window.failStream=false;
    return new Response(null,{status:507});
  }
  if (path.endsWith("events")) return new Response(new ReadableStream({
    start(c) {
      window.cursor=Number(url.searchParams.get("after_seq"));
      window.sequence=()=>seq;
      window.skipEvent=()=>{seq++;};
      (args[0].signal || args[1]?.signal)?.addEventListener("abort",()=>c.close(),{once:true});
      const frame=(type,value)=>{
        const data=event(type,value);
        return 'id: '+seq+'\ndata: '+JSON.stringify(data)+'\n\n';
      };
      window.send=(type,text)=>c.enqueue(encoder.encode(frame(type,text)));
      window.documentReplay=()=>{
        const example='question\n\n[document: example]\nvalue\n[/document]\ncontinue';
        const content='PRIVATE BODY '+'x'.repeat(1_000_000);
        const batch=Array.from({length:9}, (_,i)=>frame('user_message',
          example+'\n\n[document: <b>file'+i+'</b>.md]\n'+content+'\n[/document]'));
        c.enqueue(encoder.encode(batch.join('')));
      };
      window.fragmentedMessage=text=>{
        const event=frame('message_delta',text).replaceAll('\n','\r\n');
        const bytes=encoder.encode(': ping\r\n\r\n'+event+event+'id: '+(seq+1)+'\ndata: {"seq":');
        for(let i=0;i<bytes.length;i++)c.enqueue(bytes.subarray(i,i+1));
      };
      window.prepareReplay=(count)=>{
        const chunks=[];
        for(const [type,part] of [['thought','ab🦀'],['message','cdé']]) {
          for(let n=0;n<count;n+=200) {
            let buffer='';
            for(let i=n;i<Math.min(n+200,count);i++) buffer+=frame(type+'_delta',part);
            chunks.push(encoder.encode(buffer));
          }
          chunks.push(encoder.encode(frame(type+'_done')));
        }
        return ()=>chunks.forEach(chunk=>c.enqueue(chunk));
    }; }
  }),{headers:{"Content-Type":"text/event-stream"}});
  return Response.json({meta});
};
