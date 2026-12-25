//! Text and bounded Windows image clipboard negotiation. No file formats offered.
use crate::clipboard::MAX_TEXT;
use crate::clipboard_image::{ImageData,ImageFormat,PreparedImage,CF_DIB,CF_DIBV5,MAX_IMAGE_BYTES};
use std::{sync::Arc,time::{Instant,Duration}};
use crate::clipboard_protocol::{nested,varint};
use crate::protocol::{decode_wire,WireValue};
use std::collections::BTreeMap;

const UNICODE_TEXT:u64=13;
/// The official Mac host offers its pasteboard text as format id 0 named `public.utf8-plain-text` (observed live).
const MAC_TEXT:&str="public.utf8-plain-text";
#[derive(Clone,Copy,PartialEq,Eq,Debug)]
enum TextFormat {Windows,Mac,Dib,DibV5,Png(u64)}
impl TextFormat {
    fn of(format:&[u8])->Option<Self>{
        let id=number(format,1).ok()?;
        if id==UNICODE_TEXT{return Some(Self::Windows)}
        if id==CF_DIB{return Some(Self::Dib)}
        if id==CF_DIBV5{return Some(Self::DibV5)}
        if id>=0xc000 && (text_field(format,2).is_ok_and(|s|s=="PNG"||s=="image/png")
            ||text_field(format,3).is_ok_and(|s|s=="PNG"||s=="image/png")){return Some(Self::Png(id))}
        let named=|n|text_field(format,n).is_ok_and(|s|s==MAC_TEXT);
        (named(2)||named(3)).then_some(Self::Mac)
    }
    fn id(self)->u64{match self{Self::Windows=>UNICODE_TEXT,Self::Mac=>0,Self::Dib=>CF_DIB,Self::DibV5=>CF_DIBV5,Self::Png(id)=>id}}
    fn name(self)->&'static str{match self{Self::Windows=>"CF_UNICODETEXT",Self::Mac=>MAC_TEXT,Self::Dib=>"CF_DIB",Self::DibV5=>"CF_DIBV5",Self::Png(_)=>"PNG"}}
    /// Issue #151 reports that Windows registers even `predefined_13` as a custom format.
    /// Omit the name for predefined id 13; verified with the official Windows viewer on an X11 host.
    fn offer_name(self)->Option<&'static str>{match self{Self::Windows|Self::Dib|Self::DibV5=>None,Self::Mac=>Some(MAC_TEXT),Self::Png(_)=>Some("PNG")}}
    fn is_image(self)->bool{matches!(self,Self::Dib|Self::DibV5|Self::Png(_))}
    fn limit(self)->usize{if self.is_image(){MAX_IMAGE_BYTES}else{MAX_BYTES}}
    fn max_blocks(self)->usize{if self.is_image(){1024}else{MAX_BYTES/BLOCK_BYTES+2}}
    fn encode(self,text:&str)->Option<Vec<u8>>{match self{Self::Windows=>Some(encode_windows(text)),Self::Mac=>Some(text.as_bytes().to_vec()),_=>None}}
    fn decode(self,data:&[u8])->Result<String,&'static str>{
        match self{
            Self::Windows=>decode_windows(data),
            Self::Mac=>{
                let data=data.strip_suffix(&[0]).unwrap_or(data);
                if data.len()>MAX_TEXT{return Err("clipboard text exceeds limit");}
                let text=std::str::from_utf8(data).map_err(|_|"invalid UTF-8 clipboard text")?;
                if text.contains('\0'){return Err("embedded NUL in clipboard text");}
                Ok(text.to_owned())
            }
            _=>Err("not a text clipboard format"),
        }
    }
    fn receive(self,data:Vec<u8>)->Result<Received,&'static str>{
        if self.is_image(){
            if data.is_empty()||data.len()>MAX_IMAGE_BYTES{return Err("invalid clipboard image size")}
            let format=match self{Self::Dib=>ImageFormat::Dib,Self::DibV5=>ImageFormat::DibV5,Self::Png(_)=>ImageFormat::Png,_=>unreachable!()};
            Ok(Received::Image(ImageData{format,bytes:Arc::new(data)}))
        }else{self.decode(&data).map(Received::Text)}
    }
}
const BLOCK_BYTES:usize=0x20000;
const MAX_BYTES:usize=MAX_TEXT*2+2;
pub enum Received {Text(String), Image(ImageData)}
pub struct ResultMessages {pub messages:Vec<(u32,Vec<u8>)>,pub text:Option<String>,pub image:Option<ImageData>}
impl Default for ResultMessages {fn default()->Self{Self{messages:Vec::new(),text:None,image:None}}}
struct Pending {key:String, format:TextFormat, count:Option<usize>, blocks:BTreeMap<usize,Vec<u8>>, total:usize, started:Instant}
#[derive(Default)]
pub struct State {local:Option<String>, local_image:Option<PreparedImage>, images_enabled:bool, pending:Option<Pending>, block_base:usize}
pub fn format_ids(rpc:&[u8])->Vec<u64>{
    let Ok(Some(clip))=bytes(rpc,9) else{return Vec::new();};
    let Ok(Some(list))=bytes(clip,1) else{return Vec::new();};
    let Ok(fields)=decode_wire(list) else{return Vec::new();};
    fields.iter().filter(|f|f.number==1).filter_map(|f|match f.value{WireValue::Bytes(format)=>number(format,1).ok(),_=>None}).take(32).collect()
}

/// Structure-only dump of a clipboard RPC for diagnostics (#211): field numbers, varint values
/// (ids, status codes, counts) and byte lengths, nested up to three levels. Never prints bytes,
/// so clipboard text cannot reach the log.
pub fn shape(data:&[u8])->String{
    fn walk(data:&[u8],depth:u8,path:&mut Vec<u32>,out:&mut String){
        let Ok(fields)=decode_wire(data) else{out.push('?');return;};
        for (i,f) in fields.iter().take(16).enumerate(){
            if i>0{out.push(' ');}
            match f.value{
                WireValue::Varint(v)=>out.push_str(&format!("{}=v{}",f.number,v)),
                WireValue::Bytes(b)=>{
                    out.push_str(&format!("{}:{}b",f.number,b.len()));
                    let content=(path.as_slice()==[9,3]&&matches!(f.number,1|3))
                        ||(path.as_slice()==[10]&&f.number==2);
                    if !content&&depth<3&&!b.is_empty()&&decode_wire(b).is_ok_and(|x|!x.is_empty()){
                        path.push(f.number);out.push('{');walk(b,depth+1,path,out);out.push('}');path.pop();
                    }
                }
                _=>out.push_str(&format!("{}:other",f.number)),
            }
        }
        if fields.len()>16{out.push_str(" ...");}
    }
    let mut out=String::new();walk(data,0,&mut Vec::new(),&mut out);out
}

fn int(field:u32,value:u64,out:&mut Vec<u8>){varint(u64::from(field)<<3,out);varint(value,out);}
fn string(field:u32,value:&str,out:&mut Vec<u8>){nested(field,value.as_bytes(),out);}
fn number(data:&[u8],field:u32)->Result<u64,&'static str>{
    let fields=decode_wire(data).map_err(|_|"invalid clipboard message")?;
    match fields.iter().find(|f|f.number==field).map(|f|&f.value){
        Some(WireValue::Varint(v))=>Ok(*v),None=>Ok(0),_=>Err("invalid clipboard integer"),
    }
}
fn bytes(data:&[u8],field:u32)->Result<Option<&[u8]>,&'static str>{
    let fields=decode_wire(data).map_err(|_|"invalid clipboard message")?;
    match fields.iter().find(|f|f.number==field).map(|f|&f.value){
        Some(WireValue::Bytes(v))=>Ok(Some(*v)),None=>Ok(None),_=>Err("invalid clipboard bytes"),
    }
}
fn text_field(data:&[u8],field:u32)->Result<&str,&'static str>{
    std::str::from_utf8(bytes(data,field)?.unwrap_or(&[])).map_err(|_|"invalid clipboard string")
}
fn header(data:&[u8])->Result<&[u8],&'static str>{
    let h=bytes(data,1)?.ok_or("missing clipboard request header")?;
    if h.len()>32{return Err("clipboard header exceeds limit");}
    number(h,1)?;Ok(h)
}
fn request(id:u64,kind:u32,body:&[u8])->Vec<u8>{
    let mut h=Vec::new();int(1,id,&mut h);
    let mut clip=Vec::new();nested(kind,body,&mut clip);
    let mut rpc=Vec::new();nested(1,&h,&mut rpc);nested(9,&clip,&mut rpc);rpc
}
fn response(h:&[u8],kind:u32,body:&[u8])->Vec<u8>{
    let mut clip=Vec::new();nested(kind,body,&mut clip);
    let mut rpc=Vec::new();nested(1,h,&mut rpc);nested(5,&clip,&mut rpc);rpc
}
fn encode_windows(text:&str)->Vec<u8>{
    text.replace("\r\n","\n").replace('\n',"\r\n").encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect()
}
fn decode_windows(data:&[u8])->Result<String,&'static str>{
    if data.len()>MAX_BYTES||data.len()%2!=0{return Err("invalid Unicode clipboard length");}
    let mut chars:Vec<u16>=data.chunks_exact(2).map(|v|u16::from_le_bytes([v[0],v[1]])).collect();
    if chars.last()==Some(&0){chars.pop();}
    if chars.contains(&0){return Err("embedded NUL in clipboard text");}
    let text=String::from_utf16(&chars).map_err(|_|"invalid Unicode clipboard text")?.replace("\r\n","\n");
    if text.len()>MAX_TEXT{return Err("clipboard text exceeds limit");}Ok(text)
}
impl State{
    /// Official Windows GameViewer 4.52.0.7792 initializes expected block_id=1
    /// (render request 0x141143A3D, receiver compares at 0x1411416D2).
    /// A zero-based transfer receives ClipboardError.CB_FAILED=2, observed
    /// on TEXT 2026-12-25. Keep other dialects unchanged.
    pub fn for_windows_peer()->Self{Self{block_base:1,..Self::default()}}
    pub fn enable_images(&mut self,enabled:bool){
        self.images_enabled=enabled;
        if !enabled{self.local_image=None;if self.pending.as_ref().is_some_and(|p|p.format.is_image()){self.pending=None;}}
    }
    pub fn offer_image(&mut self,id:u64,image:PreparedImage)->Result<Vec<u8>,&'static str>{
        if !self.images_enabled{return Err("clipboard images unavailable")}
        if image.dib.len()>MAX_IMAGE_BYTES||image.dibv5.len()>MAX_IMAGE_BYTES{return Err("clipboard image exceeds limit")}
        self.local=None;self.local_image=Some(image);
        let mut list=Vec::new();
        // Predefined Windows formats must not carry a custom registration name.
        for kind in [TextFormat::DibV5,TextFormat::Dib] {
            let mut format=Vec::new();int(1,kind.id(),&mut format);nested(1,&format,&mut list);
        }
        Ok(request(id,1,&list))
    }
    fn expire(&mut self){if self.pending.as_ref().is_some_and(|p|p.started.elapsed()>Duration::from_secs(60)){self.pending=None;}}
    pub fn offer(&mut self,id:u64,text:String)->Result<Vec<u8>,&'static str>{self.offer_formats(id,text,&[TextFormat::Windows])}
    /// Viewer offers: Windows hosts pick CF_UNICODETEXT, the official Mac host its UTF-8 type.
    pub fn offer_any_host(&mut self,id:u64,text:String)->Result<Vec<u8>,&'static str>{self.offer_formats(id,text,&[TextFormat::Windows,TextFormat::Mac])}
    fn offer_formats(&mut self,id:u64,text:String,formats:&[TextFormat])->Result<Vec<u8>,&'static str>{
        if text.len()>MAX_TEXT{return Err("clipboard text exceeds limit");}
        if text.contains('\0')||encode_windows(&text).len()>MAX_BYTES{return Err("clipboard encoded text exceeds limit");}
        self.local_image=None;self.local=Some(text);
        let mut list=Vec::new();
        for kind in formats {let mut format=Vec::new();int(1,kind.id(),&mut format);if let Some(name)=kind.offer_name(){string(2,name,&mut format);}nested(1,&format,&mut list);}
        Ok(request(id,1,&list))
    }
    pub fn request(&mut self,rpc:&[u8],next:&mut impl FnMut()->u64)->Result<ResultMessages,&'static str>{
        self.expire();
        if rpc.len()>BLOCK_BYTES+4096{return Err("clipboard RPC exceeds limit");}
        let Some(clip)=bytes(rpc,9)? else{return Ok(ResultMessages::default());};
        let h=header(rpc)?;
        let mut out=ResultMessages::default();
        if let Some(list)=bytes(clip,1)?{
            out.messages.push((22,response(h,1,&[])));
            let fields=decode_wire(list).map_err(|_|"invalid clipboard format list")?;
            let offered:Vec<TextFormat>=fields.iter().filter(|f|f.number==1).filter_map(|f|match f.value{WireValue::Bytes(format)=>TextFormat::of(format),_=>None}).collect();
            let chosen_image=if self.images_enabled {
                [TextFormat::DibV5,TextFormat::Dib].into_iter().find(|f|offered.contains(f))
                    .or_else(||offered.iter().find(|f|matches!(f,TextFormat::Png(_))).copied())
            }else{None};
            let chosen=chosen_image.or_else(||if offered.contains(&TextFormat::Windows){Some(TextFormat::Windows)}
                else{offered.iter().find(|f|!f.is_image()).copied()});
            let supports_text=chosen.is_some_and(|f|!f.is_image());
            self.pending=None;
            if chosen.is_none(){
                // Format ids/names only (never data), to learn non-Windows peers' text formats.
                let formats:Vec<(u64,String)>=fields.iter().filter(|f|f.number==1).filter_map(|f|match f.value{WireValue::Bytes(format)=>Some(format),_=>None})
                    .take(8).map(|format|(number(format,1).unwrap_or(u64::MAX),decode_wire(format).ok().and_then(|x|x.into_iter().find_map(|y|match (y.number,y.value){(n,WireValue::Bytes(s)) if n!=1=>std::str::from_utf8(s).ok().map(|s|s.chars().take(48).collect()),_=>None})).unwrap_or_default())).collect();
                log::info!("Clipboard offer without a supported text format: formats={formats:?}");
            }
            log::info!("Clipboard format list acked: text supported={supports_text} image supported={}",chosen_image.is_some());
            if let Some(format)=chosen{
                let id=next();
                let epoch=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as u32;
                let key=format!("{epoch:08x}-0000-4000-8000-{:012x}",id & 0xffffffffffff);
                let mut ask=Vec::new();int(1,format.id(),&mut ask);string(2,&key,&mut ask);string(3,format.name(),&mut ask);
                self.pending=Some(Pending{key,format,count:None,blocks:BTreeMap::new(),total:0,started:Instant::now()});
                out.messages.push((21,request(id,2,&ask)));
            }
        }else if let Some(ask)=bytes(clip,2)?{
            let key=text_field(ask,2)?;
            if key.len()>256||key.is_empty(){return Err("invalid clipboard block key");}
            let id=number(ask,1)?;
            let data=if self.images_enabled&&id==CF_DIB{self.local_image.as_ref().map(|image|image.dib.clone())}
                else if self.images_enabled&&id==CF_DIBV5{self.local_image.as_ref().map(|image|image.dibv5.clone())}
                else if id==UNICODE_TEXT{self.local.as_ref().and_then(|text|TextFormat::Windows.encode(text))}
                else if text_field(ask,3).is_ok_and(|s|s==MAC_TEXT){self.local.as_ref().and_then(|text|TextFormat::Mac.encode(text))}
                else{None};
            let mut confirm=Vec::new();int(1,if data.is_some(){1}else{2},&mut confirm);string(2,key,&mut confirm);
            if let Some(data)=&data{int(3,data.chunks(BLOCK_BYTES).len() as u64,&mut confirm);}
            out.messages.push((22,response(h,2,&confirm)));
            log::info!("Clipboard data request: format id={} blocks={}",number(ask,1).unwrap_or(0),data.as_ref().map_or(0,|d|d.chunks(BLOCK_BYTES).len()));
            if let Some(data)=data{
                for (index,part) in data.chunks(BLOCK_BYTES).enumerate(){
                    let mut block=Vec::new();string(1,key,&mut block);int(2,(index+self.block_base) as u64,&mut block);nested(3,part,&mut block);
                    out.messages.push((21,request(next(),3,&block)));
                }
            }
        }else if let Some(block)=bytes(clip,3)?{
            let key=text_field(block,1)?;
            let index=usize::try_from(number(block,2)?).map_err(|_|"invalid clipboard block index")?;
            let data=bytes(block,3)?.unwrap_or(&[]);
            log::info!("Clipboard incoming block metadata: index={} bytes={}",index,data.len());
            let pending=self.pending.as_mut().ok_or("unsolicited clipboard block")?;
            if key!=pending.key{return Err("unexpected clipboard block key");}
            if index>pending.format.max_blocks()||data.len()>BLOCK_BYTES||data.len()>pending.format.limit(){return Err("clipboard block exceeds limit");}
            if pending.count.is_some_and(|count|index>count){return Err("clipboard block outside confirmed count");}
            if let Some(existing)=pending.blocks.get(&index){
                if existing!=data{return Err("conflicting clipboard block");}
            }else{
                if pending.total+data.len()>pending.format.limit()||pending.blocks.len()>=pending.format.max_blocks(){return Err("clipboard transfer exceeds limit");}
                pending.total+=data.len();pending.blocks.insert(index,data.to_vec());
            }
            let mut confirm=Vec::new();string(1,key,&mut confirm);int(2,index as u64,&mut confirm);int(3,1,&mut confirm);
            out.messages.push((22,response(h,3,&confirm)));
            match self.complete()?{
                Some(Received::Text(text))=>out.text=Some(text),
                Some(Received::Image(image))=>out.image=Some(image),
                None=>{}
            }
        }
        Ok(out)
    }
    pub fn response(&mut self,rpc:&[u8])->Result<Option<String>,&'static str>{
        Ok(match self.response_content(rpc)?{Some(Received::Text(text))=>Some(text),_=>None})
    }
    pub fn response_content(&mut self,rpc:&[u8])->Result<Option<Received>,&'static str>{
        self.expire();
        let Some(clip)=bytes(rpc,5)? else{return Ok(None);};
        if let Some(confirm)=bytes(clip,3)? {
            // Official ClipboardDataBlockConfirm {block_key=1, block_id=2, err=3}.
            // Log only delivery status and index; never the key or clipboard text.
            log::info!("Clipboard outgoing block acknowledged: index={} status={}",number(confirm,2)?,number(confirm,3)?);
            return Ok(None);
        }
        let Some(confirm)=bytes(clip,2)? else{return Ok(None);};
        let Some(pending)=self.pending.as_mut() else{return Ok(None);};
        if text_field(confirm,2)?!=pending.key{return Ok(None);}
        let status=number(confirm,1)?;
        log::info!("Clipboard data confirmation metadata: status={} block_count={}",status,number(confirm,3)?);
        if status!=1{self.pending=None;return Ok(None);}
        let count=usize::try_from(number(confirm,3)?).map_err(|_|"invalid clipboard block count")?;
        if count==0||count>pending.format.max_blocks()||pending.blocks.len()>count{self.pending=None;return Err("invalid clipboard block count");}
        pending.count=Some(count);self.complete()
    }
    fn complete(&mut self)->Result<Option<Received>,&'static str>{
        let Some(pending)=&self.pending else{return Ok(None);};
        let Some(count)=pending.count else{return Ok(None);};
        // Native providers may number wire blocks from one while their internal
        // buffer slicing uses a zero-based index. Accept a complete contiguous
        // set in either convention; never complete from a missing middle block.
        if pending.blocks.len()>count{self.pending=None;return Err("too many clipboard blocks")}
        let first=if (0..count).all(|i|pending.blocks.contains_key(&i)){0}
            else if (1..=count).all(|i|pending.blocks.contains_key(&i)){1}
            else{return Ok(None);};
        let data:Vec<u8>=(first..first+count).flat_map(|i|pending.blocks[&i].iter().copied()).collect();
        let format=pending.format;self.pending=None;format.receive(data).map(Some)
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn shape_reports_structure_without_bytes(){
        let mut confirm=Vec::new();int(1,2,&mut confirm);string(2,"secret-key",&mut confirm);
        let rpc=response(&[8,7],2,&confirm);
        let s=shape(&rpc);
        assert!(s.starts_with("1:2b{1=v7} 5:"),"{s}");
        assert!(s.contains("1=v2")&&!s.contains("secret"),"{s}");
    }
    #[test]
    fn windows_format_offer_omits_name_field_entirely(){
        for offer in [State::default().offer(42,"hi".into()).unwrap(),State::default().offer_any_host(42,"hi".into()).unwrap()]{
            assert_eq!(number(header(&offer).unwrap(),1),Ok(42));
            let list=bytes(bytes(&offer,9).unwrap().unwrap(),1).unwrap().unwrap();
            let formats=decode_wire(list).unwrap();
            let WireValue::Bytes(windows)=formats[0].value else{panic!("missing Windows format")};
            assert_eq!(windows,&[8,13]); // Only field 1: not even an empty field 2.
            assert!(decode_wire(windows).unwrap().iter().all(|field|field.number!=2));
            if formats.len()==2{
                let WireValue::Bytes(mac)=formats[1].value else{panic!("missing Mac format")};
                assert_eq!(number(mac,1),Ok(0));
                assert_eq!(bytes(mac,2),Ok(Some(MAC_TEXT.as_bytes())));
            }
        }
    }
    #[test]
    fn official_win_452_expects_first_block_id_one() {
        let mut provider=State::for_windows_peer();
        let mut receiver=State::default();
        let text="中文🙂\ntext";
        let offer=provider.offer(1,text.into()).unwrap();
        let asked=receiver.request(&offer,&mut||2).unwrap();
        let sent=provider.request(&asked.messages[1].1,&mut||3).unwrap();
        assert_eq!(sent.messages.len(),2);
        let confirm=bytes(bytes(&sent.messages[0].1,5).unwrap().unwrap(),2).unwrap().unwrap();
        assert_eq!(number(confirm,1),Ok(1));
        assert_eq!(number(confirm,3),Ok(1));
        receiver.response(&sent.messages[0].1).unwrap();
        let block=bytes(bytes(&sent.messages[1].1,9).unwrap().unwrap(),3).unwrap().unwrap();
        // Unlike our tolerant receiver, official GameViewer rejects id 0.
        assert_eq!(number(block,2),Ok(1));
        assert_eq!(receiver.request(&sent.messages[1].1,&mut||4).unwrap().text.as_deref(),Some(text));
        let mut ack=Vec::new();string(1,text_field(block,1).unwrap(),&mut ack);int(2,1,&mut ack);int(3,1,&mut ack);
        assert!(provider.response(&response(&[8,3],3,&ack)).unwrap().is_none());
    }

    #[test]
    fn unnamed_windows_offer_still_serves_utf16le_with_crlf_and_nul(){
        let mut provider=State::default();
        provider.offer(1,"A中🙂\nB\r\n".into()).unwrap();
        let mut ask=Vec::new();int(1,13,&mut ask);string(2,"test-key",&mut ask);
        let out=provider.request(&request(2,2,&ask),&mut||3).unwrap();
        assert_eq!(out.messages.iter().map(|m|m.0).collect::<Vec<_>>(),vec![22,21]);
        let confirm=bytes(bytes(&out.messages[0].1,5).unwrap().unwrap(),2).unwrap().unwrap();
        assert_eq!(number(confirm,1),Ok(1));assert_eq!(number(confirm,3),Ok(1));
        let block=bytes(bytes(&out.messages[1].1,9).unwrap().unwrap(),3).unwrap().unwrap();
        assert_eq!(text_field(block,1),Ok("test-key"));
        assert_eq!(number(block,2),Ok(0));
        assert_eq!(bytes(block,3).unwrap().unwrap(),&[0x41,0,0x2d,0x4e,0x3d,0xd8,0x42,0xde,13,0,10,0,0x42,0,13,0,10,0,0,0]);
    }
    #[test] fn mac_utf8_text_round_trips_both_directions(){
        // Mac host offer: format list {1 id 0, 2 "public.utf8-plain-text"} (observed live).
        let mut mac=Vec::new();int(1,0,&mut mac);string(2,MAC_TEXT,&mut mac);
        let mut list=Vec::new();nested(1,&mac,&mut list);
        let mut viewer=State::default();let mut id=200;let mut next=||{id+=1;id};
        let asked=viewer.request(&request(7,1,&list),&mut next).unwrap();
        assert_eq!(asked.messages.len(),2);
        let ask_rpc=&asked.messages[1].1;let clip=bytes(ask_rpc,9).unwrap().unwrap();let ask=bytes(clip,2).unwrap().unwrap();
        assert_eq!(number(ask,1),Ok(0));assert_eq!(text_field(ask,3),Ok(MAC_TEXT));
        let key=text_field(ask,2).unwrap().to_owned();
        let mut confirm=Vec::new();int(1,1,&mut confirm);string(2,&key,&mut confirm);int(3,1,&mut confirm);
        assert_eq!(viewer.response(&response(header(ask_rpc).unwrap(),2,&confirm)).unwrap(),None);
        let mut block=Vec::new();string(1,&key,&mut block);int(2,0,&mut block);nested(3,"中文 text\n".as_bytes(),&mut block);
        assert_eq!(viewer.request(&request(8,3,&block),&mut next).unwrap().text.as_deref(),Some("中文 text\n"));
        // Viewer offer lists both formats; a Mac-style ask gets UTF-8 bytes back.
        let offer=viewer.offer_any_host(9,"hi".into()).unwrap();
        assert_eq!(format_ids(&offer),vec![13,0]);
        let mut ask=Vec::new();int(1,0,&mut ask);string(2,"k",&mut ask);string(3,MAC_TEXT,&mut ask);
        let out=viewer.request(&request(10,2,&ask),&mut next).unwrap();
        let data=bytes(bytes(bytes(&out.messages[1].1,9).unwrap().unwrap(),3).unwrap().unwrap(),3).unwrap().unwrap();
        assert_eq!(data,b"hi");
        // Host-side offers are unchanged: CF_UNICODETEXT only.
        let host_offer=State::default().offer(1,"hi".into()).unwrap();
        assert_eq!(format_ids(&host_offer),vec![13]);
        let list=bytes(bytes(&host_offer,9).unwrap().unwrap(),1).unwrap().unwrap();
        let format=bytes(list,1).unwrap().unwrap();
        assert_eq!(bytes(format,2),Ok(None));
    }
    #[test]
    fn desktop_clipboard_negotiates_and_buffers_unicode_until_confirmation(){
        let text="UU-test-中文🙂\n".repeat(900);
        let mut provider=State::default();let mut receiver=State::default();let mut id=10;let mut next=||{id+=1;id};
        let offer=provider.offer(1,text.clone()).unwrap();
        let result=receiver.request(&offer,&mut next).unwrap();assert_eq!(result.messages.len(),2);
        let send=provider.request(&result.messages[1].1,&mut next).unwrap();assert_eq!(send.messages.len(),2);
        // Blocks may arrive before DataConfirm; completion waits for both.
        for (_,block) in send.messages.iter().skip(1).rev(){assert!(receiver.request(block,&mut next).unwrap().text.is_none());}
        assert_eq!(receiver.response(&send.messages[0].1).unwrap(),Some(text));
    }
    #[test]
    fn rejects_invalid_unicode_unsolicited_blocks_and_unknown_formats(){
        assert!(decode_windows(&[0,0xd8,0,0]).is_err());
        assert!(decode_windows(&[1]).is_err());
        let mut s=State::default();let mut block=Vec::new();string(1,"unknown",&mut block);nested(3,&[0,0],&mut block);
        assert!(s.request(&request(1,3,&block),&mut||2).is_err());
        let mut format=Vec::new();int(1,15,&mut format);let mut list=Vec::new();nested(1,&format,&mut list);
        let out=s.request(&request(1,1,&list),&mut||2).unwrap();assert_eq!(out.messages.len(),1);assert!(s.pending.is_none());
    }
    #[test]
    fn accepts_one_based_wire_blocks_without_breaking_zero_based_provider(){
        let mut source=State::default();let mut target=State::default();let mut id=10;let mut next=||{id+=1;id};
        let offer=source.offer(1,"中文🙂".into()).unwrap();
        let offered=target.request(&offer,&mut next).unwrap();
        let sent=source.request(&offered.messages[1].1,&mut next).unwrap();
        assert!(target.response(&sent.messages[0].1).unwrap().is_none());
        let clip=bytes(&sent.messages[1].1,9).unwrap().unwrap();
        let original=bytes(clip,3).unwrap().unwrap();
        let mut block=Vec::new();string(1,text_field(original,1).unwrap(),&mut block);int(2,1,&mut block);nested(3,bytes(original,3).unwrap().unwrap(),&mut block);
        assert_eq!(target.request(&request(99,3,&block),&mut next).unwrap().text,Some("中文🙂".into()));
    }
    #[test]
    fn windows_clipboard_image_multiblock_transfer_and_text_regression(){
        let mut sender=State::for_windows_peer();
        let mut receiver=State::for_windows_peer();
        sender.enable_images(true);receiver.enable_images(true);
        let (w,h)=(384,256);
        let rgba:Vec<u8>=(0..w*h*4).map(|n|((n*37+(n>>4)*11)&255) as u8).collect();
        let mut png=Vec::new();
        {let mut enc=png::Encoder::new(&mut png,w as u32,h as u32);enc.set_color(png::ColorType::Rgba);enc.set_depth(png::BitDepth::Eight);
         enc.write_header().unwrap().write_image_data(&rgba).unwrap();}
        let prepared=crate::clipboard_image::prepare_png(&png).unwrap();
        let expected=prepared.dibv5.clone();
        let messages=sender.offer_image(1,prepared).unwrap();
        assert_eq!(format_ids(&messages),vec![CF_DIBV5,CF_DIB]);
        let mut id=20;let mut next=||{id+=1;id};
        let request=receiver.request(&messages,&mut next).unwrap();
        let ask=bytes(bytes(&request.messages[1].1,9).unwrap().unwrap(),2).unwrap().unwrap();
        assert_eq!(number(ask,1),Ok(CF_DIBV5));
        let blocks=sender.request(&request.messages[1].1,&mut next).unwrap();
        assert!(blocks.messages.len()>3);
        assert!(receiver.response_content(&blocks.messages[0].1).unwrap().is_none());
        let mut image=None;
        for (i,(_,message)) in blocks.messages.iter().skip(1).enumerate(){
            let b=bytes(bytes(message,9).unwrap().unwrap(),3).unwrap().unwrap();
            assert_eq!(number(b,2),Ok((i+1) as u64));
            let result=receiver.request(message,&mut next).unwrap();
            assert!(result.text.is_none());
            if result.image.is_some(){image=result.image;}
        }
        let image=image.unwrap();assert_eq!(image.format,ImageFormat::DibV5);
        assert!(image.bytes.as_slice()==expected.as_slice());
        assert!(crate::clipboard_image::to_png(&image).is_ok());
        let offer=sender.offer(2,"after image".into()).unwrap();
        let asked=receiver.request(&offer,&mut next).unwrap();
        let sent=sender.request(&asked.messages[1].1,&mut next).unwrap();
        receiver.response(&sent.messages[0].1).unwrap();
        assert_eq!(receiver.request(&sent.messages[1].1,&mut next).unwrap().text.as_deref(),Some("after image"));
    }

    #[test]
    fn clipboard_text_only_peer_ignores_images_and_oversized_count(){
        let mut sender=State::for_windows_peer();sender.enable_images(true);
        let img=PreparedImage{dib:vec![0;100],dibv5:vec![0;100]};
        let offer=sender.offer_image(10,img).unwrap();
        let mut text_only=State::default();
        let result=text_only.request(&offer,&mut||11).unwrap();
        assert_eq!(result.messages.len(),1);
        let mut receiver=State::for_windows_peer();receiver.enable_images(true);
        let result=receiver.request(&offer,&mut||12).unwrap();
        let ask=bytes(bytes(&result.messages[1].1,9).unwrap().unwrap(),2).unwrap().unwrap();
        let key=text_field(ask,2).unwrap();
        let mut confirm=Vec::new();int(1,1,&mut confirm);string(2,key,&mut confirm);int(3,1025,&mut confirm);
        assert!(receiver.response_content(&response(header(&result.messages[1].1).unwrap(),2,&confirm)).is_err());
    }

}
