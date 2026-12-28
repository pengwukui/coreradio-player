/// MP3 帧解析 + ICY 元数据解析(移植自 lib/mp3.js)。
/// 用于把连续的直播流按"完整 MP3 帧"边界切分成干净的歌曲文件。

/// 一帧的解析结果
#[derive(Clone, Copy, Debug)]
pub struct FrameHeader {
    pub frame_length: usize,
    pub bitrate: u32,
    pub sample_rate: u32,
}

// 码率表(kbps)。下标 = 码率索引(1..14);0=free、15=bad 视为非法(表内置 0)。
// [layer][bitrateIdx]
static BITRATES_MPEG1_L1: [u32; 16] = [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448, 0];
static BITRATES_MPEG1_L2: [u32; 16] = [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 0];
static BITRATES_MPEG1_L3: [u32; 16] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0];
// MPEG2 与 MPEG2.5 共用(Layer III/II 为 MPEG1 的一半)
static BITRATES_MPEG2_L1: [u32; 16] = [0, 32, 48, 80, 88, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 0];
static BITRATES_MPEG2_L2: [u32; 16] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0];
static BITRATES_MPEG2_L3: [u32; 16] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0];

static SAMPLE_RATES_MPEG1: [u32; 4] = [44100, 48000, 32000, 0];
static SAMPLE_RATES_MPEG2: [u32; 4] = [22050, 24000, 16000, 0];
static SAMPLE_RATES_MPEG25: [u32; 4] = [11025, 12000, 8000, 0];

/// 解析 buf[offset..] 处的 MP3 帧头。非合法帧头返回 None。
pub fn parse_frame_header(buf: &[u8], offset: usize) -> Option<FrameHeader> {
    if offset + 4 > buf.len() {
        return None;
    }
    let b0 = buf[offset];
    let b1 = buf[offset + 1];
    let b2 = buf[offset + 2];

    // 帧同步:11 位全 1
    if b0 != 0xff || (b1 & 0xe0) != 0xe0 {
        return None;
    }

    let version_bits = (b1 >> 3) & 0x03; // 00=MPEG2.5 01=reserved 10=MPEG2 11=MPEG1
    let layer_bits = (b1 >> 1) & 0x03; // 00=reserved 01=LayerIII 10=LayerII 11=LayerI
    if version_bits == 1 || layer_bits == 0 {
        return None;
    }

    let bitrate_idx = ((b2 >> 4) & 0x0f) as usize;
    let sample_idx = ((b2 >> 2) & 0x03) as usize;
    let padding = (b2 >> 1) & 0x01;
    if bitrate_idx == 0 || bitrate_idx == 15 || sample_idx == 3 {
        return None;
    }

    // version: 3=MPEG1, 2=MPEG2, 0=MPEG2.5
    let (is_mpeg1, table_l1, table_l2, table_l3, rates): (bool, &[u32; 16], &[u32; 16], &[u32; 16], &[u32; 4]) =
        if version_bits == 3 {
            (true, &BITRATES_MPEG1_L1, &BITRATES_MPEG1_L2, &BITRATES_MPEG1_L3, &SAMPLE_RATES_MPEG1)
        } else if version_bits == 2 {
            (false, &BITRATES_MPEG2_L1, &BITRATES_MPEG2_L2, &BITRATES_MPEG2_L3, &SAMPLE_RATES_MPEG2)
        } else {
            (false, &BITRATES_MPEG2_L1, &BITRATES_MPEG2_L2, &BITRATES_MPEG2_L3, &SAMPLE_RATES_MPEG25)
        };

    // layer: 3=LayerI, 2=LayerII, 1=LayerIII
    let table = match layer_bits {
        3 => table_l1,
        2 => table_l2,
        _ => table_l3,
    };
    let kbps = table[bitrate_idx];
    if kbps == 0 {
        return None;
    }
    let bitrate = kbps * 1000;

    let sample_rate = rates[sample_idx];
    if sample_rate == 0 {
        return None;
    }

    let frame_length = match layer_bits {
        3 => {
            // Layer I
            (((12 * bitrate) / sample_rate) + padding as u32) as usize * 4
        }
        2 => {
            // Layer II
            ((144 * bitrate) / sample_rate + padding as u32) as usize
        }
        _ => {
            // Layer III:MPEG1 每帧 1152 样本(144 字节/单位),MPEG2/2.5 每帧 576 样本(72 字节/单位)
            let unit = if is_mpeg1 { 144 } else { 72 };
            ((unit * bitrate) / sample_rate + padding as u32) as usize
        }
    };

    Some(FrameHeader {
        frame_length,
        bitrate,
        sample_rate,
    })
}

/// 在 MP3 字节流中找出"干净区域":[start, end)。
/// 1) 跳过开头垃圾(ID3、半截帧),定位第一个合法帧;
/// 2) 从该处逐帧推进;遇流中垃圾(如重连接口的半截帧)向前重同步跳过,
///    重同步失败(垃圾过长)才截断;结尾不完整帧截掉。
pub fn find_clean_mp3_region(buf: &[u8]) -> (usize, usize) {
    /// 流中垃圾重同步扫描上限:半截帧最长约 417 字节(128kbps/44.1kHz 一帧),
    /// 取 8KB 留足余量;超过则视为真损坏,截断保护。
    const MAX_RESYNC: usize = 8192;

    let mut i = 0usize;
    // 1) 找第一个合法帧头
    while i + 4 <= buf.len() {
        if parse_frame_header(buf, i).is_some() {
            break;
        }
        i += 1;
    }
    let start = i;

    // 2) 从 start 逐帧解析
    let mut pos = start;
    while pos + 4 <= buf.len() {
        match parse_frame_header(buf, pos) {
            None => {
                // 失步:向前扫描跳过短垃圾后重同步;扫不到才截断
                let limit = std::cmp::min(pos + MAX_RESYNC, buf.len());
                let mut found = None;
                let mut q = pos + 1;
                while q + 4 <= limit {
                    if parse_frame_header(buf, q).is_some() {
                        found = Some(q);
                        break;
                    }
                    q += 1;
                }
                match found {
                    Some(nq) => pos = nq,
                    None => break, // 垃圾过长,截断保护
                }
            }
            Some(hdr) => {
                if pos + hdr.frame_length > buf.len() {
                    break; // 结尾不完整帧
                }
                pos += hdr.frame_length;
            }
        }
    }
    (start, pos)
}

/// 解析 ICY 元数据,提取 StreamTitle。形如:StreamTitle='Artist - Title';StreamUrl='';
/// 去除 NUL 字节后定位 StreamTitle=' 与下一个 ' 之间的内容。无标题返回 None。
pub fn parse_icy_title(s: &str) -> Option<String> {
    // 去除所有 NUL 字节(ICY 元数据用 \0 填充)
    let clean: String = s.chars().filter(|&c| c != '\0').collect();
    const KEY: &str = "StreamTitle='";
    let start = clean.find(KEY)? + KEY.len();
    let rest = &clean[start..];
    let end = rest.find('\'')?;
    let title = &rest[..end];
    if title.trim().is_empty() {
        None
    } else {
        Some(title.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_icy_title() {
        let s = "StreamTitle='The Oklahoma Kid - Mouth of Madness';StreamUrl='';\0\0\0";
        assert_eq!(
            parse_icy_title(s).unwrap(),
            "The Oklahoma Kid - Mouth of Madness"
        );
        assert!(parse_icy_title("StreamTitle='';\0\0").is_none());
        assert!(parse_icy_title("garbage").is_none());
    }

    #[test]
    fn test_frame_header_sync() {
        // 构造一个 MPEG1 Layer III 128kbps 44100Hz 帧头:FF FB 90 00
        // FF FB = 1111 1111 1111 1011 -> sync ok, version=11(MPEG1), layer=01(LayerIII), no crc
        // 90 = 1001 0000 -> bitrateIdx=1001(9)=128kbps, sampleIdx=00(44100), padding=0
        let buf = [0xff, 0xfb, 0x90, 0x00];
        let hdr = parse_frame_header(&buf, 0).unwrap();
        assert_eq!(hdr.bitrate, 128000);
        assert_eq!(hdr.sample_rate, 44100);
        // MPEG1 LayerIII 128kbps 44100: frameLength = 144*128000/44100 = 417 (floor) + 0
        assert_eq!(hdr.frame_length, 417);
    }

    #[test]
    fn test_clean_region() {
        // 一个完整的 MPEG1 LayerIII 128kbps 44100Hz 帧 = 417 字节(4 字节帧头 + 413 字节数据)
        let mut frame = vec![0xff, 0xfb, 0x90, 0x00];
        frame.extend(std::iter::repeat(0u8).take(413));
        assert_eq!(frame.len(), 417);

        let mut buf = vec![0x00, 0x11, 0x22]; // 开头 3 字节垃圾(非法帧头)
        buf.extend_from_slice(&frame);
        buf.extend_from_slice(&frame);
        buf.extend_from_slice(&[0xff, 0xfb, 0x90]); // 结尾半截帧(仅 3 字节,应被截掉)
        let (start, end) = find_clean_mp3_region(&buf);
        assert_eq!(start, 3);          // 跳过垃圾,定位到第一个完整帧
        assert_eq!(end, 3 + 417 * 2);  // 只计两个完整帧,半截帧被截掉
    }

    #[test]
    fn test_clean_region_mid_garbage() {
        // 模拟重连接口:缓冲区中部插入短垃圾(半截帧),其后仍有干净音频。
        // 修复前:在垃圾处截断,丢失全部后续音频;修复后:重同步跳过垃圾,保留到结尾。
        let mut frame = vec![0xff, 0xfb, 0x90, 0x00];
        frame.extend(std::iter::repeat(0u8).take(413));
        assert_eq!(frame.len(), 417);

        let mut buf = Vec::new();
        buf.extend_from_slice(&frame);                     // 干净帧 1
        buf.extend_from_slice(&[0x00, 0x11, 0x22, 0x44, 0x55]); // 接口垃圾 5 字节
        buf.extend_from_slice(&frame);                     // 干净帧 2(重连后的音频)
        buf.extend_from_slice(&frame);                     // 干净帧 3
        let (start, end) = find_clean_mp3_region(&buf);
        assert_eq!(start, 0);
        assert_eq!(end, buf.len()); // 垃圾被跳过,不再截断后续音频
    }

    #[test]
    fn test_clean_region_long_garbage_truncates() {
        // 垃圾超过重同步上限(8KB):视为真损坏,截断保护
        let mut frame = vec![0xff, 0xfb, 0x90, 0x00];
        frame.extend(std::iter::repeat(0u8).take(413));

        let mut buf = Vec::new();
        buf.extend_from_slice(&frame);
        buf.extend(std::iter::repeat(0x77u8).take(9000)); // 9KB 垃圾 > 8KB 上限
        buf.extend_from_slice(&frame);
        let (start, end) = find_clean_mp3_region(&buf);
        assert_eq!(start, 0);
        assert_eq!(end, 417); // 截断在垃圾前,不吞入垃圾后的数据
    }
}