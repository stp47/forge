"""Cross-engine navigation, interaction and layout checks for the mock client."""

from pathlib import Path

AUDIT_JS = Path(__file__).with_name("layout_probe.js").read_text(encoding="utf-8")

UI_MOCK = Path(__file__).with_name("ui_mock.js").read_text(encoding="utf-8")


def check_reading_position(page):
    view = page.locator("#messages")
    page.wait_for_function("typeof window.send === 'function'")
    page.evaluate(r"""send("user_message","Check <raw>\n\n[document: <notes>.md]\nHIDDEN BODY\n[/document]\n\n[document: empty.md]\n\n[/document]")""")
    page.wait_for_function("document.querySelectorAll('.msg.user .doc-status').length===2")
    assert page.locator(".msg.user").last.evaluate("""e=>{
        const icons = [...e.querySelectorAll('.doc-status')];
        return e.textContent.includes('<raw>') && e.textContent.includes('<notes>.md') &&
            !e.textContent.includes('HIDDEN BODY') && !e.querySelector('raw,notes') &&
            icons.every(i=>i.tagName==='svg' && i.getAttribute('aria-label')) &&
            icons[0].firstChild.getAttribute('d')!==icons[1].firstChild.getAttribute('d');
    }""")
    page.evaluate("for(let i=0;i<48;i++)send('system_notice','lead '+i)")
    page.evaluate(r"""send("message_delta", "~~~rust\nlet n = 1;\n")""")
    copy = page.locator("#transcript .cb").last
    copy.wait_for(state="attached")
    copy.evaluate("e=>e.focus()")
    assert view.evaluate("e=>e.scrollTop") > 0
    view.evaluate("e=>e.scrollTop=0")
    page.evaluate(r"""send("message_delta", "let x = 2;\n~~~\n");send("message_done")""")
    page.wait_for_function("document.querySelector('.cb') && !document.querySelector('.streaming')")
    assert view.evaluate("e=>e.scrollTop") == 0

    page.evaluate("""() => {
        Object.defineProperty(navigator, "clipboard", {value: {writeText(text) {
            window.copied=text;
            if(!window.rejectCopy) return new Promise((_,reject)=>{window.rejectCopy=reject});
            return Promise.resolve();
        }}});
        const button=document.querySelector('.cb');
        button.click();
        button.click();
        rejectCopy(new Error('previous write failed'));
    }""")
    page.wait_for_timeout(50)
    assert page.evaluate("copied.includes('let x = 2;') && document.querySelector('.cb.ok')!==null")
    page.evaluate("for(let i=0;i<330;i++)send('system_notice','row '+i)")
    page.wait_for_function("document.querySelector('#transcript').lastElementChild.textContent==='row 329'")
    assert view.evaluate("e=>e.scrollTop") == 0
    assert not page.locator(".older-history").count()
    anchor = page.get_by_text("row 260", exact=True)
    anchor.evaluate("e=>e.scrollIntoView({block:'center'})")
    page.evaluate("() => new Promise(resolve=>requestAnimationFrame(()=>requestAnimationFrame(()=>resolve())))")
    top = anchor.bounding_box()["y"]
    page.evaluate("send('system_notice','row 330')")
    page.wait_for_selector(".older-history", state="attached")
    assert abs(anchor.bounding_box()["y"] - top) <= 1
    for more in (True, False):
        page.evaluate("more => { window.morePages=more; document.querySelector('.older-history').click() }", more)
        page.wait_for_function("n=>document.querySelectorAll('#transcript .older-history').length===n && "
                               "document.querySelector('#transcript').textContent.includes('Earlier ')", arg=int(more))
        assert abs(anchor.bounding_box()["y"] - top) <= 1
    assert page.get_by_text("Earlier ", exact=False).count() == 2


def check_action_boundaries(page):
    page.evaluate("hits.length=0;send('turn_state',{state:'running'})")
    page.wait_for_selector('#app[data-state="running"]')
    field = page.locator("#input")
    field.fill("unsent draft")
    page.evaluate("""async () => {
        const button = document.querySelector('#send-btn');
        button.click();
        send('turn_state',{state:'idle'});
        const deadline = performance.now() + 2000;
        while (document.querySelector('#app').dataset.state !== 'idle') {
            if (performance.now() > deadline) throw Error('turn did not finish');
            await new Promise(requestAnimationFrame);
        }
        button.click();
        const input = document.querySelector('#input');
        input.value = 'edited draft';
        input.dispatchEvent(new Event('input'));
        button.click();
    }""")
    assert field.input_value() == "edited draft" and not page.evaluate("hits.length")
    field.fill("/yo")
    page.wait_for_selector(".pitem")
    page.evaluate("send('turn_state',{state:'running'})")
    page.wait_for_selector("#slash-palette", state="hidden")
    page.evaluate("send('turn_state',{state:'idle'})")
    page.wait_for_selector(".pitem")
    field.fill("")

    page.evaluate("""() => {
        for (const id of ['one', 'two'])
            send('permission_request', {req_id:id, tool_call_id:id, title:id,
                options:[{id:'y', kind:'allow_once', name:'Allow'}]});
    }""")
    page.wait_for_selector("#perm-bar")
    page.keyboard.down("Escape")
    page.wait_for_function("document.querySelector('#perm-title').textContent==='two'")
    page.keyboard.down("Escape")
    page.keyboard.up("Escape")
    assert page.evaluate("hits.splice(0)") == ["POST /api/sessions/demo/permission/one"]
    page.keyboard.press("Escape")
    page.wait_for_selector("#perm-bar", state="hidden")
    assert page.evaluate("hits.splice(0)") == ["POST /api/sessions/demo/permission/two"]

    page.evaluate("window.holdCreation=true")
    page.dblclick("#drawer-btn")
    page.locator("#projects .row-btn").first.click()
    page.wait_for_function("typeof window.completeCreation==='function'")
    page.click("#drawer-close")
    page.dblclick("#files-btn")
    page.wait_for_selector("#files-list .row")
    page.evaluate("window.beforeCreation=bootstrapCount; completeCreation()")
    page.wait_for_function("bootstrapCount>beforeCreation")
    assert page.locator("#files-list").is_visible()
    page.click("#files-close")


def check_interrupted_actions(page):
    page.evaluate("""() => {
        window.hits.length = 0;
        window.holdAction = true;
        send('turn_state', {state:'running'});
    }""")
    page.wait_for_selector('#app[data-state="running"]')
    repeat = "el => {for (let i=0;i<4;i++) el.click()}"
    page.locator("#send-btn").evaluate(repeat)
    page.wait_for_function("typeof window.releaseAction==='function'")
    assert page.evaluate("hits.splice(0)") == ["POST /api/sessions/demo/cancel"]
    page.evaluate("releaseAction(); window.releaseAction=null; send('turn_state',{state:'idle'})")
    page.wait_for_selector('#app[data-state="idle"]')
    page.dblclick("#drawer-btn")
    delete = page.locator('#sessions [data-id="demo"] .row-del')
    delete.wait_for()
    delete.evaluate(repeat)
    page.wait_for_function("typeof window.releaseAction==='function'")
    assert page.evaluate("hits.splice(0)") == ["DELETE /api/sessions/demo"]
    page.evaluate("releaseAction(); window.holdAction=false")
    page.wait_for_selector("#drawer-error")
    page.click("#drawer-close")

    page.evaluate("""() => {
        window.work = [];
        window.Worker = class {
            postMessage({file, limit}) {
                work.push('started');
                if (file.name === 'new.pdf') this.onmessage({data:{text:'x'.repeat(650000)}});
                if (file.name === 'broken.pdf') this.onmessage({data:null});
                if (file.name === 'replacement.pdf') {
                    window.finishUpload = () => this.onmessage({
                        data:limit >= 550000 ? {text:'y'.repeat(550000)} : {error:'stale limit'}
                    });
                }
            }
            terminate() { work.push('terminated'); }
        };
    }""")
    def document(name):
        return {"name": name, "mimeType": "application/octet-stream", "buffer": b"data"}

    files = page.locator("#attach-input")
    files.set_input_files([document("active.pdf"), document("second.pdf"), document("queued.pdf")])
    page.wait_for_function("work.length===2")
    files.set_input_files(document("later.pdf"))
    page.dblclick("#drawer-btn")
    page.click('#sessions [data-id="rust"] .row-main')
    page.wait_for_function("localStorage.getItem('forge.session')==='rust'")
    files.set_input_files(document("new.pdf"))
    page.wait_for_selector(".af")
    assert page.evaluate("work") == ["started", "started", "terminated", "terminated", "started", "terminated"]
    assert page.locator(".af b").all_text_contents() == ["new.pdf"]
    assert page.locator("#send-btn").is_enabled()
    errors = page.locator(".assistant.error")
    before = errors.count()
    files.set_input_files([document("replacement.pdf"), document("broken.pdf")])
    page.wait_for_function("typeof window.finishUpload === 'function'")
    page.locator(".af-x").click()
    page.evaluate("finishUpload()")
    page.wait_for_function("!document.querySelector('#send-btn').disabled")
    assert page.locator(".af b").all_text_contents() == ["replacement.pdf"]
    assert errors.count() == before + 1
    files.set_input_files([document(f"unknown-{i}.bin") for i in range(24)])
    page.wait_for_function("n=>document.querySelectorAll('.assistant.error').length>n", arg=before+1)
    assert errors.count() == before + 10


def check_touch_zoom(page, width):
    if page.context.browser.browser_type.name != "chromium" or not page.evaluate(
            "matchMedia('(any-pointer: coarse)').matches"):
        return
    cdp = page.context.new_cdp_session(page)
    try:
        for i, radius in enumerate(range(28, 125, 8)):
            points = [{"id": j, "x": width / 2 + dx, "y": 350} for j, dx in enumerate((-radius, radius))]
            cdp.send("Input.dispatchTouchEvent", {"type": "touchMove" if i else "touchStart", "touchPoints": points})
            page.wait_for_timeout(16)
        cdp.send("Input.dispatchTouchEvent", {"type": "touchEnd", "touchPoints": []})
        page.wait_for_timeout(100)
        assert page.evaluate("visualViewport.scale") == 1
    finally:
        cdp.detach()


def exercise(page, width, shots):
    page.set_default_timeout(5000)

    def shot(name):
        page.evaluate("document.fonts.ready")
        page.wait_for_timeout(80)
        assert page.evaluate("""() => ['#app','#input-wrap','.topbar','#messages','#transcript','#drawer']
            .every(sel => {const e=document.querySelector(sel); return e.scrollWidth<=e.clientWidth+1;})"""), name
        audit = page.evaluate(AUDIT_JS)
        for key in ("horizontal_overflow", "small_targets", "clipped"):
            assert not audit[key], (name, key, audit[key][:4])
        if shots:
            shots.mkdir(parents=True, exist_ok=True)
            page.screenshot(path=shots / f"{width}-{name}.png")

    def settled(opened):
        page.wait_for_function("""open => {
          const d = document.querySelector('#drawer'), s = document.querySelector('#scrim');
          return [d,s].every(el => el.hidden !== open && !el.getAnimations().length &&
            getComputedStyle(el).visibility === (open?'visible':'hidden')) &&
            d.inert !== open && document.querySelector('#app').inert === open &&
            document.querySelectorAll('[aria-controls=drawer][aria-expanded=true]').length === Number(open) &&
            Math.abs(d.getBoundingClientRect()[open?'right':'left']-innerWidth)<1;
        }""", arg=opened)

    button = page.locator("#drawer-btn")
    field = page.locator("#input")
    shot("chat")
    check_touch_zoom(page, width)
    assert page.evaluate("composerFocus===0")
    assert page.evaluate("""() => {
        const styles = sel => getComputedStyle(document.querySelector(sel));
        return styles('.msg.user').borderRadius===styles('.assistant table').borderRadius &&
               styles('.msg.user').borderTopLeftRadius==='22px' &&
               styles('.msg.user').borderBottomRightRadius==='5px' &&
               styles('#project-name').textOverflow==='clip' &&
               styles('#session-title').textOverflow==='ellipsis';
    }""")
    assert page.evaluate("""() => {
        const node = s=>document.querySelector(s);
        const agent=node('#app'), card=node('.tool-card');
        const state=agent.dataset.state, status=card.dataset.status;
        agent.dataset.state=card.dataset.status='running';
        const sample=s=>[s.width,s.height,s.borderRadius,s.flexShrink,s.animationName,
            s.animationDuration,s.animationTimingFunction].join('/');
        const phase=sample(getComputedStyle(node('#phase-status'),'::before'));
        const dot=sample(getComputedStyle(card.querySelector('.dot')));
        agent.dataset.state=state;
        card.dataset.status=status;
        const logo=node('#drawer-btn svg'), stop=node('#send-btn .i-stop rect');
        return parseFloat(getComputedStyle(logo).borderRadius)/logo.width.baseVal.value===
            stop.rx.baseVal.value/stop.width.baseVal.value &&
          phase===dot && dot.startsWith('8px/8px/50%/0/pulse/') &&
          ['#attach-btn svg','#send-btn .i-send','#jump svg'].every(sel=>{
              const svg=node(sel);
              return svg.getAttribute('width')==='22' && svg.querySelector('path').getAttribute('stroke-width')==='2';
          });
    }""")
    assert page.locator("#topbar button").count() == 2
    files = page.locator("#files-btn")
    assert not page.evaluate("window.fileCalls")
    files.click()
    assert page.locator("#drawer").is_hidden()
    files.click()
    settled(True)
    rows = page.locator("#files-list .row")
    page.wait_for_function("document.querySelectorAll('#files-list .row').length===11")
    assert page.locator("#projects-panel").is_hidden()
    assert rows.first.inner_text() == "assets"
    shot("files")
    zip_button = page.locator("#files-zip")
    zip_button.click()
    page.wait_for_selector("#zip-options")
    shot("zip")
    zip_button.click()
    assert page.locator("#zip-options").is_hidden()
    zip_button.click()
    assert page.locator("#zip-options").is_visible()
    assert page.locator("#zip-source").get_attribute("href") == "/api/projects/forge/download?path=&zip=source"
    page.keyboard.press("Escape")
    assert page.locator("#zip-options").is_hidden()
    eye = page.locator("#files-hidden")
    eye_color = eye.evaluate("e=>getComputedStyle(e).color")
    assert eye.locator(".eye-slash").is_visible()
    eye.click()
    assert eye.locator(".eye-slash").is_hidden()
    assert eye.evaluate("e=>getComputedStyle(e).color") == eye_color
    page.wait_for_function("document.querySelector('#files-list .row')?.textContent==='.forge'")
    page.locator("#files-hidden").click()
    page.locator("#files-list [data-dir=docs]").click()
    page.wait_for_selector("#files-more")
    assert page.evaluate("""() => {
        const style=(s,p)=>getComputedStyle(document.querySelector(s),p);
        const back=style('#files-up','::before'), forward=style('.tool-card summary','::after');
        return back.width===forward.width && back.height===forward.height &&
            back.borderRight===forward.borderRight && back.transform!==forward.transform;
    }""")
    assert rows.first.get_attribute("href").endswith("path=docs%2Fdeck%20%2B%20%CE%A9.pdf")
    assert "<test>.txt" in rows.nth(1).inner_text()
    assert not page.locator("#files-list test").count()
    assert page.locator("#zip-full").get_attribute("href").endswith("path=docs&zip=full")
    page.evaluate("window.failPage=true")
    page.locator("#files-more").click()
    page.wait_for_selector("#files-more")
    assert rows.count()==2 and page.locator("#files-status").inner_text()
    page.evaluate("window.failPage=false")
    page.locator("#files-more").click()
    page.wait_for_function("document.querySelectorAll('#files-list .row').length===3")
    page.locator("#files-up").click()
    page.locator("#files-list [data-dir=crates]").wait_for()
    page.locator("#files-list [data-dir=target]").click()
    page.wait_for_selector("#files-zip:enabled")
    zip_button.click()
    assert page.locator("#zip-source").is_hidden() and page.locator("#zip-full").is_visible()
    page.locator("#files-up").click()
    page.locator("#files-list [data-dir=crates]").wait_for()
    page.evaluate("window.pauseFiles=true")
    page.locator("#files-refresh").click()
    page.wait_for_function("typeof window.resumeFiles==='function'")
    page.locator("#files-close").click()
    settled(False)
    assert page.evaluate("filesSignal.aborted && document.activeElement.id==='files-btn'")
    page.evaluate("window.pauseFiles=false; window.largeFolder=true")
    files.dblclick()
    settled(True)
    page.evaluate("resumeFiles()")
    page.wait_for_selector("#files-more",state="attached")
    page.wait_for_function("document.querySelectorAll('#files-list .row').length===256")
    page.locator("#files-more").click()
    page.wait_for_function("document.querySelectorAll('#files-list .row').length===512")
    rows.last.scroll_into_view_if_needed()
    assert rows.last.get_attribute("href").endswith("path=notes%20511.txt")
    assert page.locator("#files-more").is_hidden()
    page.locator("#files-close").click()
    files.dblclick()
    settled(True)
    page.wait_for_function("document.querySelectorAll('#files-list .row').length===256")
    page.locator("#files-close").click()
    settled(False)
    page.wait_for_function("!document.querySelector('#files-list .row')")
    page.evaluate("window.largeFolder=false")
    assert page.evaluate("document.activeElement.id==='files-btn'")
    assert not page.evaluate("hits.length")
    assert page.evaluate("composerFocus===0")
    for target, color in [("read_only", "rgb(255, 207, 137)"), ("ask", "rgb(151, 237, 189)")]:
        field.fill("/readonly")
        page.dblclick("#send-btn")
        page.wait_for_selector(f'#drawer-btn[data-access="{target}"]')
        assert page.evaluate("hits.splice(0)") == ["POST /api/sessions/demo/prompt"]
        logo = button.locator("svg")
        assert logo.evaluate("el=>getComputedStyle(el).color") == color
        assert logo.evaluate("el=>el.clientWidth===36 && el.clientHeight===36")
        if target == "read_only":
            shot("readonly")
    lines = ["Check the tables.", "Compare the results.", "Save the report.", "Show the changes."]
    heights = []
    for count in range(1, 5):
        field.fill("\n".join(lines[:count]))
        metrics = page.evaluate("""() => {
            const box = s => document.querySelector(s).getBoundingClientRect();
            const a=box('#attach-btn'), b=box('#send-btn'), field=box('#input');
            return [box('#input-form').height, a.bottom-field.bottom, b.bottom-field.bottom];
        }""")
        assert metrics[1:] == [0, 0], metrics
        heights.append(metrics[0])
        if count > 1:
            shot(f"input-{count}")
    assert heights == [58, 80, 102, 102], heights
    assert field.evaluate("e=>e.clientHeight===66 && e.scrollHeight>e.clientHeight && e.scrollTop+e.clientHeight>=e.scrollHeight-1")
    field.fill("line\n" * 20)
    field.evaluate("e=>{ e.setSelectionRange(0,0); e.scrollTop=0; }")
    field.press("a")
    assert field.evaluate("e=>e.scrollTop===0 && e.selectionEnd===1")
    field.fill("")
    assert field.evaluate("e=>e.getBoundingClientRect().height>=44 && e.scrollHeight<=e.clientHeight+1")
    box = button.bounding_box()
    page.mouse.move(box["x"]+20, box["y"]+20)
    before = button.screenshot()
    page.mouse.down()
    assert before == button.screenshot(), "menu button changed on press"
    page.mouse.up()
    assert page.locator("#drawer").is_hidden()
    page.wait_for_timeout(420)
    page.evaluate("""() => {
      window.motion = [];
      for (const id of ["drawer","scrim"]) {
        const el = document.getElementById(id);
        el.addEventListener("transitionstart", e=>{
          if(e.target===el && e.propertyName!=="visibility")
            motion.push([id,el.hidden,e.propertyName]);
        });
      }
    }""")
    button.dblclick()
    settled(True)
    shot("projects")
    page.locator("#projects .row-main").first.press("Enter")
    page.wait_for_selector("#projects .row.session.sub")
    assert page.locator("#projects .row.session.sub").count() == 2
    assert page.evaluate("""() => {
        const shape = parent => {
            const row = document.querySelector(parent+' [data-id="demo"]');
            const r = row.getBoundingClientRect();
            return [r.left, r.width, r.height, ...['.dot','.row-name','.row-meta','.row-del'].flatMap(sel => {
                const b=row.querySelector(sel).getBoundingClientRect();
                return [b.left,b.top-r.top,b.width,b.height];
            })];
        };
        const recent = shape('#sessions');
        return shape('#projects').every((v,i)=>Math.abs(v-recent[i])<0.01) &&
          [...document.querySelectorAll('.row-btn,.row-del,#drawer-close')].every(el=>{
            const b=el.getBoundingClientRect(), p=el.parentElement.getBoundingClientRect();
            const strokes=['::before','::after'].map(pseudo=>getComputedStyle(el,pseudo));
            const shapeOK=el.id==='drawer-close'
              ? el.querySelector('svg').isEqualNode(document.querySelector('#files-close svg')) &&
                getComputedStyle(el.querySelector('svg')).width==='24px'
              : strokes.every(s=>s.width==='12px' && s.height==='2px');
            return b.width===44 && b.height===44 && shapeOK &&
              Math.abs(b.top+b.height/2-p.top-p.height/2)<.5 &&
              Math.abs(b.right-document.querySelector('#drawer-close').getBoundingClientRect().right)<.5;
          });
    }""")
    page.evaluate("document.activeElement.blur()")
    shot("projects-expanded")
    page.keyboard.press("Escape")
    settled(False)
    assert button.evaluate("e=>e===document.activeElement")
    motion = page.evaluate("motion")
    for closing in (True, False):
        assert ["drawer", closing, "transform"] in motion and ["scrim", closing, "opacity"] in motion, motion
    assert len(motion) == 4, motion
    button.dblclick()
    settled(True)
    assert not page.locator("#projects .row.session.sub").count()
    page.locator("#drawer-close").click()
    page.wait_for_timeout(75)
    button.dblclick()
    settled(True)
    page.locator("#scrim").click(position={"x": 8, "y": 120})
    settled(False)
    page.emulate_media(reduced_motion="reduce")
    button.dblclick()
    assert page.evaluate("!document.getElementById('drawer').getAnimations().length")
    settled(True)
    page.keyboard.press("Escape")
    settled(False)
    page.emulate_media(reduced_motion="no-preference")
    field.fill("/")
    page.wait_for_selector(".pitem")
    shot("commands")
    assert page.locator(".pitem").filter(has_text="/yolo").count()==1
    page.evaluate("send('turn_state',{state:'running'})")
    page.wait_for_selector('#app[data-state="running"]')
    assert not page.locator(".pitem").filter(has_text="/yolo").count()
    field.fill("")
    shot("running")
    page.evaluate("""send('permission_request',{req_id:'r1',tool_call_id:'t1',title:'Allow changes to src/render.rs?',
      options:[{id:'y',kind:'allow_once',name:'Allow'},
               {id:'a',kind:'allow_always',name:'Always allow file creation and full overwrites in this session'},
               {id:'n',kind:'reject_once',name:'Reject'}]})""")
    page.wait_for_selector("#perm-bar")
    assert page.locator(".conversation").evaluate("e=>e.inert")
    grant = page.locator("#perm-opts .allow_always")
    english = page.locator("html").get_attribute("lang") == "en"
    assert ("full overwrites" in grant.inner_text()) == english
    assert grant.evaluate("e=>e.scrollWidth<=e.clientWidth+1")
    shot("permission")
    focus_count = page.evaluate("composerFocus")
    page.locator("#perm-opts .allow_once").click()
    page.wait_for_selector("#input")
    assert page.evaluate("hits.splice(0)") == ["POST /api/sessions/demo/permission/r1"]
    assert page.evaluate("composerFocus") == focus_count
    page.evaluate("""send('permission_resolved',{req_id:'r1',choice:'n'});send('turn_state',{state:'idle'})""")
    page.wait_for_selector("#input")
    top = page.locator("#messages").evaluate("e=>e.scrollTop")
    page.evaluate(r"""send('message_delta',('I checked tables and formulas. History remains visible between the controls when scrolling.\n\n'+
        'I ran tests in Chromium at several viewport sizes and compared the results.\n\n').repeat(16));send('message_done')""")
    at_end = """() => {const m=document.getElementById('messages');
        return m.scrollHeight>m.clientHeight && m.scrollHeight-m.scrollTop-m.clientHeight<4}"""
    page.wait_for_selector("#jump")
    assert page.locator("#messages").evaluate("e=>e.scrollTop") == top
    page.evaluate("""() => {
        const m=document.getElementById('messages');
        m.scrollTop=Math.round((m.scrollHeight-m.clientHeight)/2);
    }""")
    page.locator("#attach-input").set_input_files([
        {"name": name, "mimeType": "text/plain", "buffer": b"test"} for name in ("notes.md","data.txt")
    ])
    page.wait_for_function("document.querySelectorAll('#attach-row .af').length===2")
    field.fill("/")
    page.wait_for_selector(".pitem")
    shot("overlay")
    assert page.evaluate("""() => {
        const rect = sel => document.querySelector(sel).getBoundingClientRect();
        const overChat = (x,y) => document.elementFromPoint(x,y)?.closest('#messages');
        const a=rect('.tb-left'), input=rect('#input-form');
        const doc=rect('.af'), cmd=rect('.pitem'), m=rect('#messages');
        return m.top===0 && m.bottom===innerHeight &&
            !!overChat((a.right+m.right)/2, a.top+15) &&
            !!overChat(doc.right+4, doc.top+15) &&
            !!overChat(cmd.right+4, cmd.top+15) &&
            !!overChat(input.left+40, input.bottom+3);
    }""")
    field.fill("")
    page.evaluate("window.keptCard = document.querySelector('#attach-row').lastElementChild")
    page.locator(".af-x").first.click()
    assert page.evaluate("keptCard.isConnected && keptCard.parentElement.childElementCount===1")
    page.locator("#attach-input").set_input_files(
        {"name": "another.txt", "mimeType": "text/plain", "buffer": b"third"})
    page.wait_for_function("document.querySelectorAll('.af').length===2")
    assert page.evaluate("keptCard.isConnected && keptCard.querySelector('b').textContent==='data.txt'")
    page.locator(".af b").last.dblclick()
    assert page.locator(".af b").all_text_contents() == ["data.txt"]
    page.locator(".af-x").click()
    assert not page.locator(".af").count()
    page.evaluate("document.getElementById('messages').scrollTop=10")
    page.evaluate("""send('message_delta','Next.\\n\\n'.repeat(50));send('message_done')""")
    page.wait_for_function("""() => {
        const last = document.querySelector('#transcript').lastElementChild;
        return !last.classList.contains('streaming') && last.querySelectorAll('p').length === 50;
    }""")
    assert page.locator("#messages").evaluate("e=>e.scrollTop<20")
    jump = page.locator("#jump")
    jump.click()
    assert page.locator("#messages").evaluate("e=>e.scrollTop<20")
    jump.click()
    page.wait_for_function(at_end)
    page.evaluate("() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve())))")
    assert page.evaluate(at_end)
    view = page.locator("#messages")
    top = view.evaluate("e=>e.scrollTop")
    page.evaluate("send('user_message','Review');send('message_delta','More text. '.repeat(100))")
    page.wait_for_selector("#jump")
    page.wait_for_function("""() => {
        const last = document.querySelector('#transcript').lastElementChild;
        return last.textContent.split('More text.').length === 101;
    }""")
    assert abs(view.evaluate("e=>e.scrollTop") - top) <= 1
    jump.dblclick()
    page.wait_for_function(at_end)
    top = view.evaluate("e=>e.scrollTop")
    page.evaluate("send('message_delta','Another line. '.repeat(80));send('message_done')")
    page.wait_for_selector("#jump")
    assert abs(view.evaluate("e=>e.scrollTop") - top) <= 1

    def visual_height(height):
        page.evaluate("""height=>{
          if (height) Object.defineProperty(visualViewport,'height',{configurable:true,value:height});
          else delete visualViewport.height;
          visualViewport.dispatchEvent(new Event('resize'));
        }""", height)

    def geometry():
        return page.evaluate("""() => ['#app','#input-form','#messages','#topbar'].map(id=>{
          const el=document.querySelector(id), r=el.getBoundingClientRect();
          return [r.top,r.bottom,el.scrollTop];
        })""")

    before = geometry()
    focus_count = page.evaluate("composerFocus")
    button.dblclick()
    settled(True)
    page.locator("#new-project").fill("draft-project")
    visual_height(365)
    page.wait_for_function("document.getElementById('drawer').clientHeight===365")
    assert geometry() == before, (before, geometry())
    visual_height(None)
    page.set_viewport_size({"width":width,"height":365})
    page.wait_for_function("document.getElementById('drawer').clientHeight===365")
    assert geometry() == before, (before, geometry())
    assert page.evaluate("document.activeElement.id==='new-project'")
    assert page.evaluate("composerFocus") == focus_count
    shot("project-keyboard")
    page.set_viewport_size({"width":width,"height":844})
    page.keyboard.press("Escape")
    settled(False)
    assert page.evaluate("composerFocus") == focus_count

    field.fill("one\ntwo\nthree\nfour")
    visual_height(365)
    assert field.evaluate("e=>e.getBoundingClientRect().bottom<=365")
    visual_height(None)
    page.set_viewport_size({"width":width,"height":365})
    assert field.evaluate("e=>e.scrollHeight>e.clientHeight && e.getBoundingClientRect().bottom<=innerHeight")
    page.set_viewport_size({"width":width,"height":844})
    focus_count = page.evaluate("composerFocus")
    for sid in ("rust", "demo"):
        button.dblclick()
        settled(True)
        if sid == "rust":
            page.evaluate("window.holdCreation=true")
            page.locator("#projects .row-btn").first.click()
            page.wait_for_function("typeof window.completeCreation==='function'")
        page.locator(f'#sessions [data-id="{sid}"] .row-main').click()
        if sid == "rust":
            page.evaluate("window.holdCreation=false; completeCreation()")
            assert page.evaluate("hits.splice(0)") == ["POST /api/sessions"]
        settled(False)
        assert page.evaluate("localStorage.getItem('forge.session')") == sid
        assert page.evaluate("composerFocus") == focus_count
    assert field.input_value() == "one\ntwo\nthree\nfour"
    page.evaluate("window.holdPrompt=true")
    page.locator("#attach-input").set_input_files({
        "name": "draft.txt", "mimeType": "text/plain", "buffer": b"original attachment"
    })
    page.wait_for_selector(".af")
    page.dblclick("#send-btn")
    page.wait_for_function("typeof window.rejectPrompt==='function'")
    button.dblclick()
    settled(True)
    page.click('#sessions [data-id="rust"] .row-main')
    settled(False)
    field.fill("other session")
    page.evaluate("window.holdPrompt=false; rejectPrompt()")
    button.dblclick()
    settled(True)
    assert field.input_value() == "other session" and not page.locator(".af").count()
    page.click('#sessions [data-id="demo"] .row-main')
    settled(False)
    assert field.input_value() == "one\ntwo\nthree\nfour"
    assert page.locator(".af b").inner_text() == "draft.txt"
    page.click(".af-x")
    assert page.evaluate("hits.splice(0)") == ["POST /api/sessions/demo/prompt"]
    page.evaluate("window.holdPrompt=true; window.rejectPrompt=null")
    field.fill("return before rejection")
    page.dblclick("#send-btn")
    page.wait_for_function("typeof window.rejectPrompt==='function'")
    for sid in ("rust", "demo"):
        button.dblclick()
        settled(True)
        page.click(f'#sessions [data-id="{sid}"] .row-main')
        settled(False)
    page.evaluate("window.holdPrompt=false; rejectPrompt()")
    page.wait_for_function("document.querySelector('#input').value==='return before rejection'")
    assert page.evaluate("hits.splice(0)") == ["POST /api/sessions/demo/prompt"]
    field.fill("draft")
    field.press("Enter")
    assert field.input_value() == "draft\n"
    page.locator("#send-btn").click()
    assert not page.evaluate("hits")
    page.locator("#send-btn").click()
    page.wait_for_function("hits.length>0")
    assert page.evaluate("hits.splice(0)") == ["POST /api/sessions/demo/prompt"]
    button.dblclick()
    settled(True)
    page.locator("#projects .row-main").first.click()
    delete = page.locator('#sessions [data-id="demo"] .row-del')
    delete.click()
    assert not page.evaluate("hits")
    delete.click()
    page.wait_for_function("!document.querySelector('#drawer [data-id=demo]')")
    assert page.evaluate("hits") == ["DELETE /api/sessions/demo"]
    page.keyboard.press("Escape")
    settled(False)
    page.wait_for_selector("#open-projects")
    button = page.locator("#open-projects")
    button.dblclick()
    settled(True)
    focus_count = page.evaluate("composerFocus")
    page.locator("#projects .row-btn").first.click()
    settled(False)
    page.wait_for_selector("#input")
    assert page.evaluate("composerFocus") == focus_count
    for state, selector in [("new", ".empty-hint"), ("empty", "#open-projects"), ("login", "#token")]:
        page.goto(page.url.partition("?")[0] + "?" + state)
        page.wait_for_selector(selector)
        shot(state)
        if state == "new":
            check_reading_position(page)
            check_action_boundaries(page)
            check_interrupted_actions(page)
        if state == "empty":
            page.locator(selector).dblclick()
            settled(True)
            project = page.locator("#new-project")
            project.fill("bad name")
            page.locator("#new-project-add").click()
            page.wait_for_selector("#drawer-error")
            project.fill("valid")
            project.press("Enter")
            assert not page.evaluate("hits")
            page.locator("#new-project-add").click()
            page.wait_for_function("hits.length===1 && !document.getElementById('new-project').value")
            page.evaluate("window.holdProject=true")
            project.fill("first")
            page.click("#new-project-add")
            page.wait_for_function("typeof window.completeProject==='function'")
            project.fill("second")
            page.evaluate("window.beforeProject=bootstrapCount; completeProject()")
            page.wait_for_function("bootstrapCount>beforeProject")
            assert project.input_value() == "second"
            page.evaluate("window.expired=true")
            page.locator("#projects .row-btn").first.click()
            page.wait_for_selector("#token")
    print("UI OK", width, "composer heights", heights, flush=True)
