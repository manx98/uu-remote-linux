//! Session-scoped native clipboard worker. No content is logged.
use tokio::sync::watch;
use crate::clipboard_image::{self,ImageData,ImageFormat,MAX_IMAGE_BYTES};

// Keep worst-case UTF-16 plus protobuf framing below webrtc0.10's65535-byte reader.
pub const MAX_TEXT: usize = 30 * 1024;

#[derive(Clone)]
pub enum Content { Text(String), Image(ImageData) }
impl Content {
    pub fn text(&self)->Option<&str>{ match self {Self::Text(text)=>Some(text),_=>None} }
    fn len(&self)->usize{match self{Self::Text(text)=>text.len(),Self::Image(image)=>image.bytes.len()}}
    fn kind(&self)->&'static str{match self{Self::Text(_)=>"text",Self::Image(_)=>"image"}}
    fn into_text(self)->Option<String>{match self{Self::Text(text)=>Some(text),_=>None}}
}
impl From<String> for Content{fn from(text:String)->Self{Self::Text(text)}}
impl From<&str> for Content{fn from(text:&str)->Self{Self::Text(text.to_owned())}}

pub struct ClipboardBridge {
    pub incoming: watch::Sender<Option<Content>>,
    pub outgoing: watch::Receiver<Option<Content>>,
    pub ready: tokio::sync::oneshot::Receiver<bool>,
    pub images: bool,
}

/// The inbound sink pair shared by every clipboard receive branch: the bridge sender once
/// the worker is up, plus the newest text held while it is still starting.
pub type SinkState = (Option<watch::Sender<Option<Content>>>, Option<Content>);

/// Deliver inbound clipboard text to the bridge, or hold the newest copy under the same lock
/// so text arriving before the bridge publishes its sink (rich offer answered early, first
/// desktop copy while the worker starts) is replayed at ready instead of dropped.
pub fn deliver_or_hold(state: &std::sync::Mutex<SinkState>, text: String) {
    deliver_content(state,Content::Text(text));
}
pub fn deliver_image(state: &std::sync::Mutex<SinkState>, image: ImageData) {
    deliver_content(state,Content::Image(image));
}
fn deliver_content(state:&std::sync::Mutex<SinkState>,content:Content) {
    let mut state=state.lock().unwrap();
    match state.0.clone(){
        Some(sink)=>{
            log::info!("Native clipboard {} received: bytes={}",content.kind(),content.len());
            sink.send_replace(Some(content));
        }
        None=>{
            log::info!("Native clipboard {} held for bridge: bytes={}",content.kind(),content.len());
            state.1=Some(content);
        }
    }
}

/// Publish the bridge and replay pending input atomically, including across
/// CONTROL/TEXT callbacks. A newer copy cannot be overwritten by the held one.
pub fn install_sink(state: &std::sync::Mutex<SinkState>, sink: watch::Sender<Option<Content>>) {
    let mut state = state.lock().unwrap();
    if let Some(content) = state.1.take() {
        log::info!("Held clipboard {} applied: bytes={}",content.kind(),content.len());
        sink.send_replace(Some(content));
    }
    state.0 = Some(sink);
}

/// All clipboard data channels of one peer share the same sink, assembly and
/// negotiated format state. The native bridge itself is owned by TEXT.
#[derive(Clone, Default)]
pub struct PeerClipboard {
    pub sink: std::sync::Arc<std::sync::Mutex<SinkState>>,
    pub assembly: std::sync::Arc<std::sync::Mutex<crate::clipboard_protocol::Assembly>>,
    pub rpc_assembly: std::sync::Arc<std::sync::Mutex<crate::clipboard_protocol::Assembly>>,
    pub rich: std::sync::Arc<std::sync::Mutex<crate::clipboard_rich::State>>,
}

impl PeerClipboard {
    pub fn new(controller:crate::input::Controller)->Self {
        let state=Self::default();
        if controller==crate::input::Controller::Windows {
            *state.rich.lock().unwrap()=crate::clipboard_rich::State::for_windows_peer();
        }
        state
    }
}

#[cfg(test)]
mod sink_tests {
    use super::deliver_or_hold;
    #[test] fn text_before_the_bridge_is_ready_is_held_and_newest_copy_wins() {
        let state = std::sync::Mutex::new((None, None));
        deliver_or_hold(&state, "older".into());
        deliver_or_hold(&state, "newer".into());
        assert_eq!(state.lock().unwrap().1.as_ref().and_then(super::Content::text), Some("newer"));
    }

    #[test]
    fn control_and_text_share_peer_state_but_not_other_peers() {
        let control = super::PeerClipboard::default();
        let text = control.clone();
        let other = super::PeerClipboard::default();
        deliver_or_hold(&control.sink, "control first".into());
        let (sink, latest) = tokio::sync::watch::channel(None);
        super::install_sink(&text.sink, sink);
        assert_eq!(latest.borrow().as_ref().and_then(super::Content::text), Some("control first"));
        deliver_or_hold(&control.sink, "control second".into());
        assert_eq!(latest.borrow().as_ref().and_then(super::Content::text), Some("control second"));
        assert!(other.sink.lock().unwrap().0.is_none());
        assert!(other.sink.lock().unwrap().1.is_none());
        // A TEXT offer is answered using the identical rich state on CONTROL.
        let offer = text.rich.lock().unwrap().offer(1, "test".into()).unwrap();
        let mut viewer = crate::clipboard_rich::State::default();
        let asks = viewer.request(&offer,&mut ||2).unwrap();
        let ask = asks.messages.iter().find(|m|m.0==21).unwrap();
        let replies = control.rich.lock().unwrap().request(&ask.1,&mut||3).unwrap();
        assert_eq!(replies.messages.len(),2);
        let confirm = replies.messages.iter().find(|m|m.0==22).unwrap();
        viewer.response(&confirm.1).unwrap();
        let block = replies.messages.iter().find(|m|m.0==21).unwrap();
        assert_eq!(viewer.request(&block.1,&mut||4).unwrap().text.as_deref(),Some("test"));
    }
}

#[cfg(target_os = "linux")]
extern "C" {
    fn clipboard_open_mode(display: *const libc::c_char, images:libc::c_int) -> *mut libc::c_void;
    fn clipboard_set(handle: *mut libc::c_void, text: *const u8, length: usize) -> libc::c_int;
    fn clipboard_set_image(handle: *mut libc::c_void, data:*const u8, length:usize)->libc::c_int;
    fn clipboard_poll_kind(handle: *mut libc::c_void, out: *mut u8, capacity: usize, kind:*mut libc::c_int) -> libc::c_int;
    fn clipboard_close(handle: *mut libc::c_void);
}

pub fn start(display: String) -> ClipboardBridge {start_with_images(display,false)}

pub fn start_with_images(display: String,images:bool) -> ClipboardBridge {
    if display == "wayland:native" { return start_wayland(); }
    if display == "wayland:portal" || display.starts_with("kms:") {
        let (incoming,_)=watch::channel(None);let (_,outgoing)=watch::channel(None);
        let (sender,ready)=tokio::sync::oneshot::channel();let _=sender.send(false);
        return ClipboardBridge {incoming,outgoing,ready,images:false};
    }
    let (incoming, mut input) = watch::channel::<Option<Content>>(None);
    let (output, outgoing) = watch::channel(None);
    let (ready_tx, ready) = tokio::sync::oneshot::channel();
    #[cfg(target_os = "linux")]
    tokio::task::spawn_blocking(move || {
        let Ok(display) = std::ffi::CString::new(display) else {
            let _ = ready_tx.send(false); return;
        };
        let handle = unsafe { clipboard_open_mode(display.as_ptr(),images as libc::c_int) };
        if handle.is_null() { let _ = ready_tx.send(false); return; }
        let _ = ready_tx.send(true);
        let mut buffer = vec![0; if images{MAX_IMAGE_BYTES}else{MAX_TEXT}];
        while !output.is_closed() && input.has_changed().is_ok() {
            if input.has_changed().unwrap_or(false) {
                let incoming=input.borrow_and_update().clone();
                match incoming {
                    Some(Content::Text(text)) if text.len()<=MAX_TEXT=>{
                        if unsafe{clipboard_set(handle,text.as_ptr(),text.len())}!=0{log::warn!("Native clipboard ownership failed");}
                    }
                    Some(Content::Image(image)) if images=>{
                        match clipboard_image::to_png(&image){
                            Ok(png)=>{
                                if unsafe{clipboard_set_image(handle,png.as_ptr(),png.len())}!=0{log::warn!("Native clipboard image ownership failed");}
                                else{log::info!("Native clipboard image applied: bytes={}",png.len());}
                            }
                            Err(reason)=>log::warn!("Native clipboard image rejected: {reason}"),
                        }
                    }
                    _=>{}
                }
            }
            let mut kind=0;
            let length=unsafe{clipboard_poll_kind(handle,buffer.as_mut_ptr(),buffer.len(),&mut kind)};
            if length>=0 {
                let data=&buffer[..length as usize];
                if kind==1&&data.len()<=MAX_TEXT {
                    if let Ok(text)=std::str::from_utf8(data){
                        output.send_replace(Some(Content::Text(text.to_owned())));
                    }
                }else if kind==2&&images&&!data.is_empty(){
                    output.send_replace(Some(Content::Image(ImageData{format:ImageFormat::Png,bytes:std::sync::Arc::new(data.to_vec())})));
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        unsafe { clipboard_close(handle) };
    });
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (display, input, output);
        let _ = ready_tx.send(false);
    }
    ClipboardBridge { incoming, outgoing, ready, images }
}

fn start_wayland() -> ClipboardBridge {
    use tokio::io::{AsyncReadExt,AsyncWriteExt};
    use std::process::Stdio;
    let (incoming,mut input)=watch::channel::<Option<Content>>(None);
    let (output,outgoing)=watch::channel(None);
    let (ready_tx,ready)=tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        for program in ["wl-copy","wl-paste"] {
            let result=tokio::time::timeout(std::time::Duration::from_secs(2),
                tokio::process::Command::new(program).arg("--version").kill_on_drop(true)
                .stdout(Stdio::null()).stderr(Stdio::null()).status()).await;
            if !matches!(result,Ok(Ok(status)) if status.success()) { let _=ready_tx.send(false); return; }
        }
        let _=ready_tx.send(true);
        let mut owner:Option<tokio::process::Child>=None;
        let mut last=None;
        let mut tick=tokio::time::interval(std::time::Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _=output.closed()=>break,
                changed=input.changed()=>{
                    if changed.is_err() { break; }
                    let text=input.borrow_and_update().clone().and_then(Content::into_text);
                    if let Some(text)=text.filter(|s|s.len()<=MAX_TEXT) {
                        if let Some(mut child)=owner.take() { let _=child.kill().await; }
                        if let Ok(mut child)=tokio::process::Command::new("wl-copy")
                            .args(["--foreground","--type","text/plain;charset=utf-8"])
                            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).spawn() {
                            if let Some(mut stdin)=child.stdin.take() {
                                let written=tokio::time::timeout(std::time::Duration::from_secs(2),stdin.write_all(text.as_bytes())).await;
                                if matches!(written,Ok(Ok(()))) { last=Some(text); }
                            }
                            owner=Some(child);
                        }
                    }
                },
                _=tick.tick()=>{
                    // Bound both content and duration; never log clipboard text.
                    let read=async {
                        let mut child=tokio::process::Command::new("wl-paste").args(["--no-newline","--type","text"])
                            .stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn().ok()?;
                        let mut bytes=Vec::new();
                        child.stdout.take()?.take((MAX_TEXT+1) as u64).read_to_end(&mut bytes).await.ok()?;
                        if bytes.len()>MAX_TEXT { return None; }
                        if !child.wait().await.ok()?.success() { return None; }
                        String::from_utf8(bytes).ok()
                    };
                    if let Ok(Some(text))=tokio::time::timeout(std::time::Duration::from_secs(2),read).await {
                        if last.as_ref()!=Some(&text) { last=Some(text.clone()); output.send_replace(Some(Content::Text(text))); }
                    }
                },
            }
        }
        if let Some(mut child)=owner { let _=child.kill().await; }
    });
    ClipboardBridge { incoming,outgoing,ready,images:false }
}

#[cfg(all(test,target_os="linux",feature="wayland"))]
mod wayland_acceptance {
    use super::*;
    use tokio::io::AsyncWriteExt;
    use std::process::Stdio;
    #[tokio::test]
    #[ignore = "requires the isolated uu-hyprland-test desktop"]
    async fn native_clipboard_roundtrip() {
        assert!(std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap().trim()=="uu-hyprland-test",
            "Refusing to alter clipboard outside the isolated test VM");
        assert!(std::env::var_os("WAYLAND_DISPLAY").is_some());
        let mut bridge=start("wayland:native".into());
        assert!(tokio::time::timeout(std::time::Duration::from_secs(3),&mut bridge.ready).await.unwrap().unwrap());
        let incoming="UU Wayland test\n中文 ✓";
        bridge.incoming.send_replace(Some(incoming.into()));
        let received=tokio::time::timeout(std::time::Duration::from_secs(3),async {
            loop {
                use tokio::io::AsyncReadExt;
                let mut child=tokio::process::Command::new("wl-paste").args(["--no-newline","--type","text"])
                    .kill_on_drop(true).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
                let mut bytes=Vec::new();
                child.stdout.take().unwrap().take((MAX_TEXT+1) as u64).read_to_end(&mut bytes).await.unwrap();
                if bytes.len()<=MAX_TEXT && child.wait().await.unwrap().success() && bytes==incoming.as_bytes() { break; }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }).await;
        assert!(received.is_ok(),"Native clipboard did not receive inbound text");
        let mut owner=tokio::process::Command::new("wl-copy").args(["--foreground","--type","text/plain;charset=utf-8"])
            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).spawn().unwrap();
        let external="UU native outbound test";
        let mut pipe=owner.stdin.take().unwrap(); pipe.write_all(external.as_bytes()).await.unwrap(); drop(pipe);
        let changed=tokio::time::timeout(std::time::Duration::from_secs(3),async {
            loop {
                bridge.outgoing.changed().await.unwrap();
                if bridge.outgoing.borrow_and_update().as_ref().and_then(Content::text)==Some(external) { break; }
            }
        }).await;
        assert!(changed.is_ok(),"Bridge did not report native outbound text");
        drop(bridge);
        owner.kill().await.unwrap();
    }
}

/// Portal Clipboard shares the authorized video/input Arc and survives native handle renewal.
pub fn start_portal(session: std::sync::Arc<crate::portal::PortalSession>) -> ClipboardBridge {
    let (incoming,mut input)=watch::channel::<Option<Content>>(None);
    let (output,outgoing)=watch::channel(None);
    let (ready_tx,ready)=tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        // GNOME closes the native portal while locked. A desktop connection
        // starts its TEXT channel before CONTROL auto-unlock/capture recovery.
        // Wait for that same Arc to recover instead of permanently disabling
        // clipboard on an already authorized but temporarily closed session.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !session.is_alive() && std::time::Instant::now() < deadline {
            if output.is_closed() || input.has_changed().is_err() { return; }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let available=session.clipboard_ready(); let _=ready_tx.send(available);
        if !available { return; }
        let mut last=None; let mut pending=None; let mut deferred=false;
        while !output.is_closed() && input.has_changed().is_ok() {
            if input.has_changed().unwrap_or(false) {
                pending=input.borrow_and_update().clone().and_then(Content::into_text).filter(|text|text.len()<=MAX_TEXT);
                deferred=false;
            }
            if let Some(text)=pending.as_ref() {
                if session.clipboard_set(text).is_ok() {
                    log::info!("Native clipboard text applied: bytes={}",text.len());
                    last=pending.take(); deferred=false;
                } else if !deferred {
                    // Locked or mid-recovery: the loop retries every 100 ms, warn once per update.
                    log::warn!("Native clipboard set deferred: portal session not ready");
                    deferred=true;
                }
            }
            if let Some(text)=session.clipboard_poll() {
                if last.as_ref()!=Some(&text) { last=Some(text.clone()); output.send_replace(Some(Content::Text(text))); }
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    });
    ClipboardBridge {incoming,outgoing,ready,images:false}
}


