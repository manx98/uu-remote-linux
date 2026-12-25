//! Bounded image clipboard conversion. Windows packed DIB/DIBV5, Linux PNG.
//! No file access; all dimensions, offsets and decoded sizes are checked.
use std::{io::Cursor,sync::Arc};

pub const MAX_IMAGE_BYTES:usize=50*1024*1024;
const MAX_PIXELS:usize=12_000_000; // includes 3840x2160
pub const CF_DIB:u64=8;
pub const CF_DIBV5:u64=17;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum ImageFormat {Png,Dib,DibV5}
#[derive(Clone,PartialEq,Eq)]
pub struct ImageData {pub format:ImageFormat,pub bytes:Arc<Vec<u8>>}
pub struct PreparedImage {pub dib:Vec<u8>,pub dibv5:Vec<u8>}
struct Rgba {width:usize,height:usize,pixels:Vec<u8>}

fn dimensions(w:usize,h:usize)->Result<usize,&'static str>{
    if w==0||h==0||w>8192||h>8192{return Err("invalid clipboard image dimensions")}
    w.checked_mul(h).filter(|&n|n<=MAX_PIXELS).ok_or("clipboard image pixel limit exceeded")
}
fn u16_at(data:&[u8],at:usize)->Result<u16,&'static str>{
    Ok(u16::from_le_bytes(data.get(at..at+2).ok_or("truncated DIB")?.try_into().unwrap()))
}
fn u32_at(data:&[u8],at:usize)->Result<u32,&'static str>{
    Ok(u32::from_le_bytes(data.get(at..at+4).ok_or("truncated DIB")?.try_into().unwrap()))
}
fn put32(data:&mut [u8],at:usize,v:u32){data[at..at+4].copy_from_slice(&v.to_le_bytes());}
fn put16(data:&mut [u8],at:usize,v:u16){data[at..at+2].copy_from_slice(&v.to_le_bytes());}

fn decode_png(data:&[u8])->Result<Rgba,&'static str>{
    if data.len()>MAX_IMAGE_BYTES{return Err("clipboard PNG exceeds limit")}
    let mut decoder=png::Decoder::new(Cursor::new(data));
    decoder.set_transformations(png::Transformations::EXPAND|png::Transformations::STRIP_16);
    decoder.set_limits(png::Limits{bytes:MAX_IMAGE_BYTES*2});
    let mut reader=decoder.read_info().map_err(|_|"invalid clipboard PNG")?;
    let w=reader.info().width as usize;let h=reader.info().height as usize;
    let n=dimensions(w,h)?;
    let size=reader.output_buffer_size().filter(|&s|s<=n*4).ok_or("clipboard PNG output exceeds limit")?;
    let mut raw=vec![0;size];
    let info=reader.next_frame(&mut raw).map_err(|_|"invalid clipboard PNG data")?;
    let mut pixels=Vec::with_capacity(n*4);
    match info.color_type {
        png::ColorType::Rgba=>pixels.extend_from_slice(&raw[..info.buffer_size()]),
        png::ColorType::Rgb=>for p in raw[..info.buffer_size()].chunks_exact(3){pixels.extend_from_slice(&[p[0],p[1],p[2],255]);},
        png::ColorType::Grayscale=>for &p in &raw[..info.buffer_size()]{pixels.extend_from_slice(&[p,p,p,255]);},
        png::ColorType::GrayscaleAlpha=>for p in raw[..info.buffer_size()].chunks_exact(2){pixels.extend_from_slice(&[p[0],p[0],p[0],p[1]]);},
        _=>return Err("unsupported clipboard PNG color"),
    }
    if pixels.len()!=n*4{return Err("clipboard PNG dimension mismatch")}
    Ok(Rgba{width:w,height:h,pixels})
}

fn encode_png(img:&Rgba)->Result<Vec<u8>,&'static str>{
    dimensions(img.width,img.height)?;
    let mut out=Vec::new();
    {
        let mut enc=png::Encoder::new(&mut out,img.width as u32,img.height as u32);
        enc.set_color(png::ColorType::Rgba);enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut writer=enc.write_header().map_err(|_|"clipboard PNG encode failed")?;
        writer.write_image_data(&img.pixels).map_err(|_|"clipboard PNG encode failed")?;
    }
    if out.len()>MAX_IMAGE_BYTES{return Err("clipboard PNG exceeds limit")}
    Ok(out)
}
fn valid_mask(mask:u32)->bool{
    if mask==0{return false}
    let shifted=mask>>mask.trailing_zeros();
    shifted & shifted.wrapping_add(1)==0
}
fn component(pixel:u32,mask:u32)->u8{
    if mask==0{return 255}
    let shift=mask.trailing_zeros();let max=mask>>shift;
    (((((pixel&mask)>>shift) as u64)*255+u64::from(max)/2)/u64::from(max)) as u8
}
fn decode_dib(data:&[u8])->Result<Rgba,&'static str>{
    if data.len()>MAX_IMAGE_BYTES{return Err("clipboard DIB exceeds limit")}
    let header=u32_at(data,0)? as usize;
    if !matches!(header,40|52|56|108|124)||header>data.len(){return Err("unsupported clipboard DIB header")}
    let width=u32_at(data,4)? as i32;let height=u32_at(data,8)? as i32;
    if width<=0||height==0||height==i32::MIN{return Err("invalid clipboard DIB dimensions")}
    let (w,h)=(width as usize,height.unsigned_abs() as usize);
    let n=dimensions(w,h)?;
    let bits=u16_at(data,14)?;
    let compression=u32_at(data,16)?;
    if u16_at(data,12)?!=1||!matches!(bits,24|32)||!matches!(compression,0|3|6)
        ||(bits==24&&compression!=0){return Err("unsupported clipboard DIB pixel format")}
    let mut offset=header;
    let mut masks=[0x00ff0000,0x0000ff00,0x000000ff,0];
    if compression==3||compression==6 {
        if compression==6&&header==52{return Err("missing clipboard DIB alpha mask")}
        masks[0]=u32_at(data,40)?;masks[1]=u32_at(data,44)?;masks[2]=u32_at(data,48)?;
        if header>=56||compression==6{masks[3]=u32_at(data,52)?}
        if header==40{offset=if compression==6{56}else{52};}
        if !masks[..3].iter().all(|&m|valid_mask(m))||masks[3]!=0&&!valid_mask(masks[3]){
            return Err("invalid clipboard DIB masks")
        }
        for i in 0..4{for j in i+1..4{if masks[i]&masks[j]!=0{return Err("overlapping clipboard DIB masks")}}}
    }
    let colors=u32_at(data,32)? as usize;
    offset=offset.checked_add(colors.checked_mul(4).ok_or("invalid DIB colors")?).ok_or("invalid DIB offset")?;
    // A packed V5 DIB may store an embedded profile after the pixels; reject
    // ambiguous profile-before-pixels layouts instead of interpreting profile bytes.
    if header==124 {
        let profile=u32_at(data,112)? as usize;let profile_size=u32_at(data,116)? as usize;
        if profile_size!=0&&profile<offset{return Err("invalid clipboard DIB profile")}
    }
    let stride=(w*(bits as usize/8)+3)&!3;
    let end=offset.checked_add(stride.checked_mul(h).ok_or("invalid DIB stride")?).ok_or("invalid DIB end")?;
    if end>data.len(){return Err("truncated clipboard DIB pixels")}
    if header==124&&u32_at(data,116)?!=0&&(u32_at(data,112)? as usize)<end{return Err("unsupported DIB profile layout")}
    let mut pixels=vec![0;n*4];
    for y in 0..h {
        let sy=if height>0{h-1-y}else{y};
        let line=&data[offset+sy*stride..offset+(sy+1)*stride];
        let dst=&mut pixels[y*w*4..(y+1)*w*4];
        if bits==24{
            for (s,d) in line.chunks_exact(3).take(w).zip(dst.chunks_exact_mut(4)){d.copy_from_slice(&[s[2],s[1],s[0],255]);}
        }else{
            for (s,d) in line.chunks_exact(4).take(w).zip(dst.chunks_exact_mut(4)){
                let px=u32::from_le_bytes(s.try_into().unwrap());d.copy_from_slice(&[component(px,masks[0]),component(px,masks[1]),component(px,masks[2]),component(px,masks[3])]);
            }
        }
    }
    Ok(Rgba{width:w,height:h,pixels})
}
fn dib(img:&Rgba,v5:bool)->Result<Vec<u8>,&'static str>{
    dimensions(img.width,img.height)?;
    let bpp=if v5{4}else{3};let header=if v5{124}else{40};
    let stride=(img.width*bpp+3)&!3;let size=stride*img.height;
    if size+header>MAX_IMAGE_BYTES{return Err("clipboard DIB exceeds limit")}
    let mut out=vec![0;size+header];
    put32(&mut out,0,header as u32);put32(&mut out,4,img.width as u32);put32(&mut out,8,img.height as u32);
    put16(&mut out,12,1);put16(&mut out,14,(bpp*8) as u16);put32(&mut out,16,if v5{3}else{0});put32(&mut out,20,size as u32);
    if v5{
        for (i,m) in [0x00ff0000u32,0x0000ff00,0x000000ff,0xff000000].into_iter().enumerate(){put32(&mut out,40+i*4,m);}
        put32(&mut out,56,0x73524742); // LCS_sRGB
        put32(&mut out,108,4); // LCS_GM_IMAGES
    }
    for y in 0..img.height {
        let old=&img.pixels[y*img.width*4..(y+1)*img.width*4];
        let at=header+(img.height-1-y)*stride;
        let dst=&mut out[at..at+img.width*bpp];
        for (p,d) in old.chunks_exact(4).zip(dst.chunks_exact_mut(bpp)){
            if v5 {d.copy_from_slice(&[p[2],p[1],p[0],p[3]]);}
            else {
                let flat=|c:u8|((u16::from(c)*u16::from(p[3])+255*(255-u16::from(p[3]))+127)/255) as u8;
                d.copy_from_slice(&[flat(p[2]),flat(p[1]),flat(p[0])]);
            }
        }
    }
    Ok(out)
}
pub fn prepare_png(bytes:&[u8])->Result<PreparedImage,&'static str>{
    let image=decode_png(bytes)?;
    Ok(PreparedImage{dib:dib(&image,false)?,dibv5:dib(&image,true)?})
}
pub fn to_png(image:&ImageData)->Result<Vec<u8>,&'static str>{
    match image.format{
        // Re-encode to validate input, strip arbitrary metadata, and bound decompression.
        ImageFormat::Png=>encode_png(&decode_png(&image.bytes)?),
        ImageFormat::Dib|ImageFormat::DibV5=>encode_png(&decode_dib(&image.bytes)?),
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn clipboard_image_odd_width_padding_and_alpha(){
        let img=Rgba{width:3,height:2,pixels:vec![255,0,0,255,0,255,0,128,0,0,255,0,20,40,60,255,80,90,100,255,200,210,220,255]};
        let prepared=prepare_png(&encode_png(&img).unwrap()).unwrap();
        assert_eq!(prepared.dib.len(),40+12*2);
        assert_eq!(decode_dib(&prepared.dibv5).unwrap().pixels,img.pixels);
        let p=decode_dib(&prepared.dib).unwrap().pixels;
        assert_eq!(&p[..12],&[255,0,0,255,127,255,127,255,255,255,255,255]);
        assert_eq!(&p[12..],&img.pixels[12..]);
        let png=to_png(&ImageData{format:ImageFormat::DibV5,bytes:Arc::new(prepared.dibv5)}).unwrap();
        assert_eq!(decode_png(&png).unwrap().pixels,img.pixels);
    }
    #[test]fn clipboard_image_top_down_and_malformed_bounds(){
        let img=Rgba{width:1,height:2,pixels:vec![0,0,0,255,255,255,255,255]};
        let mut data=dib(&img,false).unwrap();
        put32(&mut data,8,(-2i32) as u32);
        assert_eq!(decode_dib(&data).unwrap().pixels,[255,255,255,255,0,0,0,255]);
        data.pop();assert!(decode_dib(&data).is_err());
        let mut data=dib(&img,true).unwrap();put32(&mut data,4,u32::MAX);assert!(decode_dib(&data).is_err());
        let mut data=dib(&img,true).unwrap();put32(&mut data,44,0x00ff0000);assert!(decode_dib(&data).is_err());
        assert!(prepare_png(b"not a png").is_err());
    }
}
