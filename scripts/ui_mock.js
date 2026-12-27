const real = window.fetch;
const meta = {id:"demo", project:"forge", title:"Optimize rendering of Markdown", status:"idle",
              created_at:1, updated_at:8, last_seq:0, turns:4, access:"ask"};
const sessions=[meta, {...meta, id:"api",project:"atlas",updated_at:3,title:"Test API",status:"running"},
  {...meta,id:"rust",updated_at:1,title:"Build on Linux"}];
const projects=["forge","atlas","notes"].map((name,i)=>({name,path:"/"+name,sessions:2-i}));
const commands=[["context","Context and token usage"],["model","Model for all sessions"],
  ["status","Server status and Git"],["readonly","Read-only access"],["yolo","Automatic approval"]]
  .map(([name,description])=>({name,description,args:""}));
let seq=0;
const event=(type,v={})=>({seq:++seq,ts:1,kind:{type,...(typeof v==="string"?{text:v}:v)}});
const encoder=new TextEncoder();
window.hits=[];
window.composerFocus=0;
document.addEventListener("focusin",event=>{
  if(event.target.id==="input") composerFocus++;
});
window.fetch = async (...args) => {
  const request=args[0], url=new URL(request.url || request,location.href), path=url.pathname;
  if(!path.startsWith("/api/")) return real(...args);
  const method=request.method || args[1]?.method || "GET";
  if(method!=="GET")hits.push(method+" "+path);
  if(window.holdAction && (method==="DELETE" || path.endsWith("/cancel"))){
    await new Promise(resolve=>{window.releaseAction=resolve});
    return Response.json({error:"busy"},{status:409});
  }
  if(path==="/api/projects/forge/files"){
    window.fileCalls=(window.fileCalls || 0)+1;
    const qp=url.searchParams;
    if(window.pauseFiles){
      window.filesSignal=request.signal || args[1]?.signal;
      await new Promise(resolve=>{window.resumeFiles=resolve;});
      return new Response("",{status:401});
    }
    if(window.failPage && qp.has("after"))return new Response("",{status:429});
    if(window.largeFolder){
      const offset=Number(qp.get("after")||0);
      const entries=Array.from({length:256},(_,i)=>({name:"notes "+(i+offset)+".txt",size:i}));
      return Response.json({entries,partial:false,next:offset?null:"256",source_available:true});
    }
    const names=qp.has("after")?["notes.txt"]:qp.get("path")?["deck + Ω.pdf","<test>.txt"]:
      ["assets","crates","docs","scripts","static","target","vendor","Cargo.lock","Cargo.toml","LICENSE","README.md"];
    if(qp.get("hidden")==="true")names.unshift(".forge");
    const sizes={"Cargo.lock":96789,"Cargo.toml":2421,"LICENSE":1082,"README.md":3600,
      "deck + Ω.pdf":3524101,"<test>.txt":12,"notes.txt":0};
    const entries=names.map(name=>({name,size:sizes[name]??null}));
    return Response.json({entries,partial:false,source_available:qp.get("path")!=="target",
      next:qp.get("path")&&!qp.has("after")?"a + &":null});
  }
  if(path.endsWith("bootstrap")){
    window.bootstrapCount=(window.bootstrapCount||0)+1;
    if(location.search==="?login")return new Response("",{status:401});
    return Response.json({version:"0.1.0",data_dir:"",projects,sessions:location.search==="?empty"?[]:sessions,
      commands,max_body_bytes:8388608,prompt_limits:{input_tokens:918080,attachment_tokens:350000}});
  }
  if(path.endsWith("history")){
    const before = Number(url.searchParams.get("before"));
    if(before){
      const events=[{seq:before-1,ts:1,kind:{type:"system_notice",text:"Earlier "+before}}];
      return Response.json({events,through:before-1,before:window.morePages?before-1:null,
        instance:"probe",phase:"idle"});
    }
    const events=location.search==="?new"?[]:[
      event("user_message","Check how to render large tables faster on a phone."),
      event("thought_delta","Checking the layout at 360 px."), event("thought_done"),
      event("tool_call",{id:"f",kind:"shell",status:"running",title:"cargo test -p forge-client"}),
      event("tool_call_update",{id:"f",content:"120 passed",status:"ok"}),
      event("message_delta","Table updates are faster. Completed rows stay in the DOM, and the browser repaints only the changed area.\n\n| Test | Before | After |\n|:---|---:|---:|\n| 20 rows | 1180 ms | 666 ms |\n| Formulas | 8/12 | 12/12 |\n\nThe scroll position stays fixed when the response ends."),
      event("message_done")];
    meta.last_seq=seq;
    return Response.json({events,through:seq,before:null,instance:"probe",phase:"idle"});
  }
  if(path.endsWith("events"))return new Response(new ReadableStream({
    start(c){
      (request.signal || args[1]?.signal)?.addEventListener("abort",()=>c.close(),{once:true});
      window.send=(type,v)=>{const e=event(type,v);c.enqueue(encoder.encode('id: '+seq+'\ndata: '+JSON.stringify(e)+'\n\n'));};
    }}),{headers:{"Content-Type":"text/event-stream"}});
  if(method==="POST" && path.endsWith("prompt")){
    const body=JSON.parse(request.text ? await request.text() : args[1].body);
    if(window.holdPrompt){
      await new Promise(resolve=>{window.rejectPrompt=resolve});
      return Response.json({error:"rejected"},{status:400});
    }
    if(body.text==="/readonly"){
      meta.access=meta.access==="read_only"?"ask":"read_only";
      return Response.json({ok:true,output:"",report:{kind:"access",read_only:meta.access==="read_only"}});
    }
    return Response.json({ok:true},{status:202});
  }
  if(method==="DELETE"){
    const index=sessions.findIndex(row=>path.endsWith("/"+row.id));
    if(index>=0)sessions.splice(index,1);
    return new Response(null,{status:204});
  }
  if(method==="POST" && path.endsWith("projects")){
    if(window.holdProject)await new Promise(resolve=>{window.completeProject=resolve});
    return Response.json(projects[0]);
  }
  if(method==="POST" && path.endsWith("sessions")){
    if(window.expired)return new Response(null,{status:401});
    if(window.holdCreation) await new Promise(resolve=>{ window.completeCreation=resolve; });
    return Response.json(meta);
  }
  if(method==="POST")return Response.json({ok:true});
  return Response.json({meta:sessions.find(s=>path.endsWith(s.id))||meta});
};
