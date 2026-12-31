// key presses and clicks against pages that log the events they see, with the logs a browser
// gives for the same input

use crate::host::{EngineHost, InputEvent, PointerButton};
use crate::layout::Size;
use crate::navigation::{Browser, ResourceBundle};

use crate::script::{KeyModifiers, native_control};

const HEAD: &str = "<!doctype html><style>body{margin:0;font:16px Arial}\
    body>div,body>form,body>details{height:30px}</style>\
    <script>const out = []; const log = (entry) => { out.push(entry); };</script>";

fn press(host: &mut EngineHost, name: &str) {
    let mut modifiers = KeyModifiers::default();
    let mut name = name;
    while let Some((held, rest)) = name.split_once('+').filter(|(held, _)| !held.is_empty()) {
        match held {
            "ctrl" => modifiers.control = true,
            "shift" => modifiers.shift = true,
            "alt" => modifiers.alt = true,
            "cmd" => modifiers.meta = true,
            _ => panic!("no modifier {held}"),
        }
        name = rest;
    }
    let key = if name == "Space" { " " } else { name };
    let mut modifiers = native_control(modifiers, key);
    let character = key.chars().next().filter(|_| key.chars().count() == 1);
    modifiers.shift |= character.is_some_and(|key| key.is_ascii_uppercase() || key == '!');
    let code = match character {
        None => name.to_string(),
        Some(' ') => "Space".to_string(),
        Some('!') => "Digit1".to_string(),
        Some(',') => "Comma".to_string(),
        Some('.') => "Period".to_string(),
        Some('/') => "Slash".to_string(),
        Some(';') => "Semicolon".to_string(),
        Some('[') => "BracketLeft".to_string(),
        Some('-') => "Minus".to_string(),
        Some('+') => "Equal".to_string(),
        Some(digit) if digit.is_ascii_digit() => format!("Digit{digit}"),
        Some(letter) => format!("Key{}", letter.to_ascii_uppercase()),
    };
    let key_event = |pressed| InputEvent::Key {
        key: key.to_string(),
        code: code.clone(),
        modifiers,
        repeat: false,
        pressed,
    };
    host.input(key_event(true)).expect("a key goes down");
    if character.is_some() && modifiers.type_text() {
        let text = key.to_string();
        host.input(InputEvent::TextInput { text })
            .expect("a key types");
    }
    host.input(key_event(false)).expect("a key comes up");
}

fn replay(html: &str, steps: &str) -> String {
    let mut resources = ResourceBundle::default();
    resources
        .insert(
            "/index.html",
            "text/html; charset=utf-8",
            format!("{HEAD}{html}").into_bytes(),
        )
        .expect("the page is accepted");
    let size = Size {
        width: 800.0,
        height: 600.0,
    };
    let mut host = EngineHost::new(Browser::new(resources), size);
    host.navigate("https://app.ceri.invalid/")
        .expect("the page loads");
    for step in steps.split("; ") {
        // a user is never so quick that what a step leaves for later waits for the next
        host.input(InputEvent::AdvanceTime(0)).expect("tasks run");
        let (verb, argument) = step.split_once(' ').unwrap_or((step, ""));
        match verb {
            "key" => press(&mut host, argument),
            "type" => argument
                .chars()
                .for_each(|character| press(&mut host, &character.to_string())),
            "focus" => {
                host.evaluate(&format!("document.getElementById('{argument}').focus()"))
                    .expect("focus moves");
            }
            "press" => {
                let (x, y) = argument.split_once(',').expect("a point");
                let (x, y) = (x.parse().expect("x"), y.parse().expect("y"));
                let button = PointerButton::Primary;
                for event in [
                    InputEvent::PointerDown { x, y, button },
                    InputEvent::PointerUp { x, y, button },
                    InputEvent::Click { x, y },
                ] {
                    host.input(event).expect("the pointer presses");
                }
            }
            "note" => {
                host.input(InputEvent::AdvanceTime(60))
                    .expect("time passes");
                host.evaluate("out.push('|')").expect("a note is taken");
            }
            _ => panic!("no step {verb}"),
        }
    }
    host.input(InputEvent::AdvanceTime(60))
        .expect("time passes");
    host.evaluate("out.join(' ')").expect("the log reads")
}

// what each page logs, where a bar marks a moment for timers to run. Edge gave these logs, but
// for undo, which takes smaller steps back here, and for scrolling to a field, which brings the
// whole field into view and not just its caret
const CASES: &[(&str, &str, &str, &str)] = &[
    (
        "activation",
        r##"<div><button id=b>b</button></div><div><a id=a href="#x">a</a></div><div><input type=checkbox id=c></div><div><input type=radio name=r id=r1 checked><input type=radio name=r id=r2><input type=radio name=r id=r3 disabled></div><details id=d><summary id=s>s</summary></details><div><input type=submit id=sb value=s></div>
<script>for (const t of ["keydown","keypress","keyup","click","input","change"]) document.addEventListener(t, e => log(t[0]+t[t.length-1]+":"+e.target.id+":"+(e.keyCode??"")+":"+(e.charCode??"")+":"+(e.which??"")+":"+(e.detail??"")+":"+(e.pointerId??"")));</script>"##,
        "key Tab; key Enter; key Space; note; key Tab; key Enter; key Space; note; key Tab; key Enter; key Space; note; key Tab; key ArrowDown; key ArrowDown; key ArrowLeft; key Space; note; key Tab; key Enter; key Space; note; key Tab; key Enter; note",
        r##"kn::9:0:9:0: kp:b:9:0:9:0: kn:b:13:0:13:0: ks:b:13:13:13:0: ck:b:::1:0:-1 kp:b:13:0:13:0: kn:b:32:0:32:0: ks:b:32:32:32:0: kp:b:32:0:32:0: ck:b:::1:0:-1 | kn:b:9:0:9:0: kp:a:9:0:9:0: kn:a:13:0:13:0: ck:a:::1:0:-1 kp:a:13:0:13:0: kn:a:32:0:32:0: ks:a:32:32:32:0: kp:a:32:0:32:0: | kn:a:9:0:9:0: kp:c:9:0:9:0: kn:c:13:0:13:0: ks:c:13:13:13:0: kp:c:13:0:13:0: kn:c:32:0:32:0: ks:c:32:32:32:0: kp:c:32:0:32:0: ck:c:::1:0:-1 it:c::::: ce:c::::: | kn:c:9:0:9:0: kp:r1:9:0:9:0: kn:r1:40:0:40:0: ck:r2:::1:0:-1 it:r2::::: ce:r2::::: kp:r2:40:0:40:0: kn:r2:40:0:40:0: ck:r1:::1:0:-1 it:r1::::: ce:r1::::: kp:r1:40:0:40:0: kn:r1:37:0:37:0: ck:r2:::1:0:-1 it:r2::::: ce:r2::::: kp:r2:37:0:37:0: kn:r2:32:0:32:0: ks:r2:32:32:32:0: kp:r2:32:0:32:0: | kn:r2:9:0:9:0: kp:s:9:0:9:0: kn:s:13:0:13:0: ks:s:13:13:13:0: ck:s:::1:0:-1 kp:s:13:0:13:0: kn:s:32:0:32:0: ks:s:32:32:32:0: kp:s:32:0:32:0: ck:s:::1:0:-1 | kn:s:9:0:9:0: kp:sb:9:0:9:0: kn:sb:13:0:13:0: ks:sb:13:13:13:0: ck:sb:::1:0:-1 kp:sb:13:0:13:0: |"##,
    ),
    (
        "prevented",
        r##"<div><button id=b>b</button></div><div><button id=b2>b</button></div><div><button id=b3>b</button></div>
<script>b.onkeydown = e => e.preventDefault(); b2.onkeypress = e => e.preventDefault(); b3.onkeyup = e => e.preventDefault(); for (const n of [b,b2,b3]) n.onclick = () => log("click " + n.id);</script>"##,
        "focus b; key Enter; key Space; note; focus b2; key Enter; key Space; note; focus b3; key Enter; key Space",
        r##"| click b2 | click b3"##,
    ),
    (
        "implicit",
        r##"<form id=f1><input id=i1><button id=s1>go</button></form><form id=f2><input id=i2><button id=s2 disabled>go</button></form><form id=f3><input id=i3></form><form id=f4><input id=i4><input id=j4></form><form id=f5><input type=checkbox id=i5><input type=submit id=s5></form><form id=f6><input type=checkbox id=i6><input type=hidden><input id=j6></form>
<script>document.onsubmit = e => { e.preventDefault(); log("submit " + e.target.id + " by " + (e.submitter && e.submitter.id)); }; document.onclick = e => log("click " + e.target.id + e.detail); document.onchange = e => log("change " + e.target.id)</script>"##,
        "focus i1; type ab; key Enter; key Enter; note; focus i2; key Enter; note; focus i3; type x; key Enter; note; focus i4; type x; key Enter; note; focus i5; key Enter; note; focus i6; key Enter; note; focus j6; key Enter",
        r##"change i1 click s10 submit f1 by s1 click s10 submit f1 by s1 | | change i3 submit f3 by null | change i4 | click s50 submit f5 by s5 | | submit f6 by null"##,
    ),
    (
        "editing",
        r##"<div><input id=i value="one two"></div><div><input id=o></div>
<script>for (const t of ["beforeinput","input","change","select","focusin","focusout"]) document.addEventListener(t, e => log(t+":"+e.target.id+":"+e.inputType+":"+e.data+":"+e.target.value+":"+e.target.selectionStart+"-"+e.target.selectionEnd+":"+e.cancelable));</script>"##,
        "focus i; note; key End; type ab; note; key Backspace; note; key ctrl+Backspace; note; key ctrl+z; note; key ctrl+z; note; key ctrl+y; note; key Home; key Delete; key ctrl+Delete; note; key ctrl+a; type X; note; focus o; note",
        r##"focusin:i:undefined:undefined:one two:0-0:false | beforeinput:i:insertText:a:one two:7-7:true input:i:insertText:a:one twoa:8-8:false beforeinput:i:insertText:b:one twoa:8-8:true input:i:insertText:b:one twoab:9-9:false | beforeinput:i:deleteContentBackward:null:one twoab:9-9:true input:i:deleteContentBackward:null:one twoa:8-8:false | beforeinput:i:deleteWordBackward:null:one twoa:8-8:true input:i:deleteWordBackward:null:one :4-4:false | beforeinput:i:historyUndo:null:one :4-4:true input:i:historyUndo:null:one twoa:8-8:false | beforeinput:i:historyUndo:null:one twoa:8-8:true input:i:historyUndo:null:one twoab:9-9:false | beforeinput:i:historyRedo:null:one twoab:9-9:true input:i:historyRedo:null:one twoa:8-8:false | beforeinput:i:deleteContentForward:null:one twoa:0-0:true input:i:deleteContentForward:null:ne twoa:0-0:false beforeinput:i:deleteWordForward:null:ne twoa:0-0:true input:i:deleteWordForward:null:twoa:0-0:false | select:i:undefined:undefined:twoa:0-4:false beforeinput:i:insertText:X:twoa:0-4:true input:i:insertText:X:X:1-1:false | change:i:undefined:undefined:X:1-1:false focusout:i:undefined:undefined:X:1-1:false focusin:o:undefined:undefined::0-0:false |"##,
    ),
    (
        "undo",
        r##"<div><textarea id=i rows=4 cols=20></textarea></div>
<script>i.addEventListener("input", e => log(e.inputType + ":" + JSON.stringify(i.value) + i.selectionStart));</script>"##,
        "focus i; type abc; key Enter; type de; key ArrowLeft; type f; note; key ctrl+z; key ctrl+z; key ctrl+z; key ctrl+z; note; key ctrl+shift+z; key ctrl+y; key ctrl+y; key ctrl+y; note",
        r##"insertText:"a"1 insertText:"ab"2 insertText:"abc"3 insertLineBreak:"abc\n"4 insertText:"abc\nd"5 insertText:"abc\nde"6 insertText:"abc\ndfe"6 | historyUndo:"abc\nde"5 historyUndo:"abc\n"4 historyUndo:"abc"3 historyUndo:""0 | historyRedo:"abc"3 historyRedo:"abc\n"4 historyRedo:"abc\nde"5 historyRedo:"abc\ndfe"6 |"##,
    ),
    (
        "lines",
        r##"<div><textarea id=i rows=5 cols=20>abcd
ef

ghij</textarea></div>
<script>i.addEventListener("keyup", e => log(e.key + i.selectionStart + "-" + i.selectionEnd + i.selectionDirection));</script>"##,
        "focus i; key ctrl+Home; key End; key ArrowDown; key ArrowDown; key ArrowDown; key ArrowDown; key ArrowUp; key ArrowUp; key ArrowUp; key ArrowUp; note; key shift+ArrowDown; key shift+ArrowDown; key shift+End; key ArrowLeft; key Home; key ctrl+End; key Home",
        r##"Home0-0forward End4-4forward ArrowDown7-7forward ArrowDown8-8forward ArrowDown13-13forward ArrowDown13-13forward ArrowUp8-8forward ArrowUp7-7forward ArrowUp4-4forward ArrowUp0-0forward | ArrowDown0-7forward ArrowDown0-8forward End0-8forward ArrowLeft0-0forward Home0-0forward End13-13forward Home9-9forward"##,
    ),
    (
        "presses",
        r##"<div><input id=i></div><div><button id=b>b</button></div><div id=t tabindex=0><button id=u disabled style="display:none"></button><b id=w style="display:inline-block;width:40px">w</b></div><div id=p>plain</div><div><button id=q onmousedown="event.preventDefault()">q</button></div><div><label id=l>lab<input type=checkbox id=c></label></div>
<script>for (const t of ["mousedown","focusin","focusout","mouseup","click"]) document.addEventListener(t, e => log(t+":"+e.target.id));</script>"##,
        "press 20,15; note; press 5,45; note; press 20,15; note; press 5,135; note; press 5,75; note; press 60,105; note; press 20,15; press 10,165; note",
        r##"mousedown:i focusin:i mouseup:i click:i | mousedown:b focusout:i focusin:b mouseup:b click:b | mousedown:i focusout:b focusin:i mouseup:i click:i | mousedown:q mouseup:q click:q | mousedown:w focusout:i focusin:t mouseup:w click:w | mousedown:p focusout:t mouseup:p click:p | mousedown:i focusin:i mouseup:i click:i mousedown:l focusout:i mouseup:l click:l focusin:c click:c |"##,
    ),
    (
        "codes",
        r##"<div><input id=i></div>
<script>for (const t of ["keydown","keypress"]) i.addEventListener(t, e => log(t[3]+":"+e.key+":"+e.code+":"+e.keyCode+":"+e.charCode+":"+e.which));</script>"##,
        "focus i; type aA1!,./;[; key F5; key Insert; key Escape; key Enter; key shift+Enter; key ctrl+b; key ctrl+Enter; key alt+b; key ArrowUp; key Backspace; key Delete",
        r##"d:a:KeyA:65:0:65 p:a:KeyA:97:97:97 d:A:KeyA:65:0:65 p:A:KeyA:65:65:65 d:1:Digit1:49:0:49 p:1:Digit1:49:49:49 d:!:Digit1:49:0:49 p:!:Digit1:33:33:33 d:,:Comma:188:0:188 p:,:Comma:44:44:44 d:.:Period:190:0:190 p:.:Period:46:46:46 d:/:Slash:191:0:191 p:/:Slash:47:47:47 d:;:Semicolon:186:0:186 p:;:Semicolon:59:59:59 d:[:BracketLeft:219:0:219 p:[:BracketLeft:91:91:91 d:F5:F5:116:0:116 d:Insert:Insert:45:0:45 d:Escape:Escape:27:0:27 d:Enter:Enter:13:0:13 p:Enter:Enter:13:13:13 d:Enter:Enter:13:0:13 p:Enter:Enter:13:13:13 d:b:KeyB:66:0:66 d:Enter:Enter:13:0:13 p:Enter:Enter:13:13:13 d:b:KeyB:66:0:66 d:ArrowUp:ArrowUp:38:0:38 d:Backspace:Backspace:8:0:8 d:Delete:Delete:46:0:46"##,
    ),
    (
        "taborder",
        r##"<div><button id=a tabindex=2>a</button><button id=b tabindex=1>b</button><button id=c style="display:none">c</button><button id=d style="visibility:hidden">d</button><div id=e tabindex=-1><a href=x id=f>f</a></div></div><div><input type=radio name=r id=r1><input type=radio name=r id=r2><input type=radio name=r id=r3></div><details><summary id=s>s</summary><button id=g>g</button></details><div><input type=radio name=q id=q1><input type=radio name=q id=q2 checked><button id=h>h</button></div>
<script>document.addEventListener("focusin", e => log(e.target.id));</script>"##,
        "key Tab; key Tab; key Tab; key Tab; key Tab; key Tab; key Tab; note; focus h; key shift+Tab; key shift+Tab; key shift+Tab; key shift+Tab; note; focus e; key Tab; note",
        r##"b a f r1 s q2 h | q2 s r1 f | e f |"##,
    ),
    (
        "scrolling",
        r##"<style>button,input{display:block;box-sizing:border-box;width:60px;height:20px;margin:0}</style><div><input id=i></div><div><button id=b>b</button></div><div style="height:3000px"></div><div style="position:fixed;top:60px;left:0;width:100px;height:90px;overflow:auto" id=o><p style="height:400px;margin:0">o</p></div>
<script>document.addEventListener("keyup", (e) => setTimeout(() => log(e.key + Math.round(scrollY) + "," + o.scrollTop), 30));</script>"##,
        "key ArrowDown; note; key Space; note; key shift+Space; note; key PageDown; note; key End; note; key ctrl+Home; note; focus b; key Space; note; key ArrowDown; note; key Home; note; focus i; key Space; note; key ArrowDown; note; key PageDown; note; key ctrl+Home; note; press 20,100; key ArrowDown; note; key End; note; key ArrowDown; note; key Home; key ArrowUp; note; key PageUp; note",
        r##"ArrowDown40,0 |  565,0 |  40,0 | PageDown565,0 | End2460,0 | Home0,0 |  0,0 | ArrowDown40,0 | Home0,0 |  0,0 | ArrowDown0,0 | PageDown525,0 | Home0,0 | ArrowDown0,40 | End0,310 | ArrowDown40,310 | Home0,0 ArrowUp0,0 | PageUp0,0 |"##,
    ),
    (
        "reveal",
        r##"<style>button,input{display:block;box-sizing:border-box;width:60px;height:20px;margin:0}</style><div><button id=a>a</button></div><div style="height:1000px"></div><div><button id=b>b</button></div><div style="height:1000px"></div><div><input id=c></div><div id=o style="height:100px;overflow:auto"><div style="height:300px"></div><button id=d>d</button><div style="height:300px"></div></div><div style="height:1000px"></div>
<script>const s = () => log(Math.round(scrollY) + "," + Math.round(o.scrollTop)); document.addEventListener("keyup", () => setTimeout(s, 30));</script>"##,
        "key Tab; note; key Tab; note; key Tab; note; key Tab; note; key ctrl+Home; note; focus b; key Shift; note; focus a; key Shift; note; focus d; key Shift; note; focus c; key PageUp; note; type x; note",
        r##"0,0 | 740,0 | 1770,0 | 1770,260 | 1770,0 | 740,0 | 0,0 | 1840,260 | 1315,260 | 1480,260 |"##,
    ),
];

#[test]
fn keys_and_clicks_do_what_they_do_in_a_browser() {
    for (name, html, steps, log) in CASES {
        let mut log = log.to_string();
        if cfg!(target_os = "macos") {
            // option with a letter types a character there
            log = log.replace(
                "d:b:KeyB:66:0:66 d:ArrowUp",
                "d:b:KeyB:66:0:66 p:b:KeyB:98:98:98 d:ArrowUp",
            );
        }
        assert_eq!(replay(html, steps), log, "{name}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn command_arrows_scroll_a_page_to_its_ends() {
    let html = r#"<div style="height:3000px"></div><script>addEventListener("scroll", () => log(Math.round(scrollY)));</script>"#;
    let steps = "key ArrowDown; note; key cmd+ArrowDown; note; key cmd+ArrowUp; note";
    let log = replay(html, steps);
    let stops = log.split('|').map(str::trim).collect::<Vec<_>>();
    assert_eq!((stops[0], stops[2]), ("40", "0"), "{log}");
    assert!(
        stops[1].parse::<f32>().is_ok_and(|end| end > 2000.0),
        "{log}"
    );
}
