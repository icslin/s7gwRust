//! BACnet 报文编解码（只做从站用得到的部分）
//!
//! 依据 ISO 16484-5 / ASHRAE 135 第 20 章「BACnet PDU 编码」：
//!
//! ```text
//! 标签首字节：bits7..4 = 标签号   bit3 = 类型(0=应用 1=上下文)   bits2..0 = 长度/值/类型(LVT)
//! ```
//!
//! LVT 的含义：`0..4` = 长度就是它本身；`5` = 长度在后一个字节（扩展长度）；
//! `6` = 构造数据的**起始**标签；`7` = 构造数据的**结束**标签。
//!
//! 所以「上下文标签 3 的起始标签」= `(3 << 4) | 0x08 | 6` = `0x3E`，
//! 结束标签 = `0x3F`。ReadProperty 应答里的属性值、WriteProperty 请求里的
//! property-value 都是用这两个字节包起来的——这一点很容易写错，
//! 写成 `0x2E/0x2F` 时 YABE / 组态能收到帧却解不出值。
//!
//! 本文件不做分段（segmentation）：请求带分段标志时直接拒答，见 lib.rs。

// =====================================================================
// 常用常量
// =====================================================================

/// BACnet 字符串字符集：0 = ANSI X3.4（ASCII 兼容，也常被当作 UTF-8 用）
pub const CHARSET_ANSI: u8 = 0;
/// BACnet 字符串字符集：1 = IBM/Microsoft DBCS（简体中文即 GBK/GB2312）
pub const CHARSET_DBCS: u8 = 1;
/// BACnet 字符串字符集：5 = UCS-2（这里按 UTF-16BE 编码，中文兼容性最好）
pub const CHARSET_UCS2: u8 = 5;

/// 当前非 ASCII 文本用的字符集（由 config.ini 的 `bacnet中文编码` 决定，默认 UCS-2）
static TEXT_CHARSET: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(CHARSET_UCS2);

/// 设置非 ASCII 文本的字符集（`CHARSET_ANSI` = UTF-8 正文，`CHARSET_UCS2` = UTF-16BE）
pub fn set_text_charset(v: u8) {
    TEXT_CHARSET.store(v, std::sync::atomic::Ordering::Relaxed);
}

fn text_charset() -> u8 {
    TEXT_CHARSET.load(std::sync::atomic::Ordering::Relaxed)
}

/// 本机接受的 APDU 最大长度（写进 Device 对象的 max-apdu-length-accepted）
pub const MAX_APDU: u16 = 480;
/// 不支持分段（写入 Device 对象的 segmentation-supported）
pub const SEGMENTATION_NONE: u8 = 3;

/// 应用标签号
pub const TAG_NULL: u8 = 0;
pub const TAG_BOOL: u8 = 1;
pub const TAG_UNSIGNED: u8 = 2;
pub const TAG_SIGNED: u8 = 3;
pub const TAG_REAL: u8 = 4;
pub const TAG_CHAR: u8 = 7;
pub const TAG_BITSTR: u8 = 8;
pub const TAG_ENUM: u8 = 9;
pub const TAG_OBJID: u8 = 12;

/// 对象类型号
pub const OT_ANALOG_INPUT: u16 = 0;
pub const OT_ANALOG_VALUE: u16 = 2;
pub const OT_BINARY_INPUT: u16 = 3;
pub const OT_BINARY_VALUE: u16 = 5;
pub const OT_DEVICE: u16 = 8;

/// 属性号（只列用到的）
pub const PROP_APDU_TIMEOUT: u32 = 11;
pub const PROP_APPLICATION_SOFTWARE_VERSION: u32 = 12;
pub const PROP_DESCRIPTION: u32 = 28;
pub const PROP_EVENT_STATE: u32 = 36;
pub const PROP_FIRMWARE_REVISION: u32 = 44;
pub const PROP_MAX_APDU_LENGTH_ACCEPTED: u32 = 62;
pub const PROP_MODEL_NAME: u32 = 70;
pub const PROP_NUMBER_OF_APDU_RETRIES: u32 = 73;
pub const PROP_OBJECT_IDENTIFIER: u32 = 75;
pub const PROP_OBJECT_LIST: u32 = 76;
pub const PROP_OBJECT_NAME: u32 = 77;
pub const PROP_OBJECT_TYPE: u32 = 79;
pub const PROP_OUT_OF_SERVICE: u32 = 81;
pub const PROP_POLARITY: u32 = 84;
pub const PROP_PRESENT_VALUE: u32 = 85;
/// 属性表：客户端（YABE、Desigo 等）靠它列出对象有哪些属性，没有它属性面板是空的（v0.12.8）
/// 注意：ASHRAE 135 里 property-list = 371（87 是 priority-array，v0.12.12 修正）
pub const PROP_PROPERTY_LIST: u32 = 371;
/// 设备支持的对象类型位串（v0.12.8）
pub const PROP_PROTOCOL_OBJECT_TYPES_SUPPORTED: u32 = 96;
/// 设备支持的服务位串：客户端据此判断"能不能写"（v0.12.8）
pub const PROP_PROTOCOL_SERVICES_SUPPORTED: u32 = 97;
pub const PROP_PROTOCOL_VERSION: u32 = 98;
/// 「读全部属性」的通配属性号，只用于 ReadPropertyMultiple（v0.12.8）
/// 注意：ASHRAE 135 里 all = 8（v0.12.12 修正，原来错写成 4194303）
pub const PROP_ALL: u32 = 8;
/// 「读必选属性」，同样只用于 RPM（v0.12.9）；标准值 105
pub const PROP_REQUIRED: u32 = 105;
/// 「读可选属性」，本网关没有可选属性，按标准回空列表（v0.12.9）；标准值 80
pub const PROP_OPTIONAL: u32 = 80;
pub const PROP_SEGMENTATION_SUPPORTED: u32 = 107;
pub const PROP_STATUS_FLAGS: u32 = 111;
pub const PROP_SYSTEM_STATUS: u32 = 112;
pub const PROP_UNITS: u32 = 117;
pub const PROP_VENDOR_IDENTIFIER: u32 = 120;
pub const PROP_VENDOR_NAME: u32 = 121;
pub const PROP_PROTOCOL_REVISION: u32 = 139;

/// 错误类别 / 错误码
pub const ERR_CLASS_OBJECT: u32 = 1;
pub const ERR_CLASS_PROPERTY: u32 = 2;
pub const ERR_INVALID_DATA_TYPE: u32 = 9;
pub const ERR_UNKNOWN_OBJECT: u32 = 31;
pub const ERR_UNKNOWN_PROPERTY: u32 = 32;
pub const ERR_WRITE_ACCESS_DENIED: u32 = 40;

/// 拒绝原因：无法识别的服务
pub const REJECT_UNRECOGNIZED_SERVICE: u8 = 9;

// =====================================================================
// 标签编码
// =====================================================================

/// 拼标签首字节
pub fn tag_octet(number: u8, context: bool, lvt: u8) -> u8 {
    (number << 4) | u8::from(context) * 0x08 | (lvt & 0x07)
}

/// 构造数据的起始标签（`number` = 3 → 0x3E）
pub fn opening(number: u8) -> u8 {
    tag_octet(number, true, 6)
}

/// 构造数据的结束标签（`number` = 3 → 0x3F）
pub fn closing(number: u8) -> u8 {
    tag_octet(number, true, 7)
}

/// 标签头（长度 ≤ 4 直接编码；否则用扩展长度字节，最大 255）
fn head(number: u8, context: bool, len: usize) -> Vec<u8> {
    if len <= 4 {
        vec![tag_octet(number, context, len as u8)]
    } else {
        // 超过 255 的属性值（几千点位的 Object_List）会被拆成多次 RPC 之外的场景，
        // 这里截断到 255 只是编码兜底，正常点位数不会碰到
        vec![tag_octet(number, context, 5), len.min(255) as u8]
    }
}

/// 上下文标签 + 无符号整数（1~4 字节，按值收窄）
pub fn ctx_unsigned(number: u8, v: u32) -> Vec<u8> {
    let len = if v == 0 {
        1
    } else {
        ((32 - v.leading_zeros() as usize) + 7) / 8
    };
    let mut out = head(number, true, len);
    let be = v.to_be_bytes();
    out.extend_from_slice(&be[4 - len..]);
    out
}

/// 上下文标签 + 枚举（1 字节，属性号都 ≤ 255）
pub fn ctx_enum(number: u8, v: u32) -> Vec<u8> {
    ctx_unsigned(number, v)
}

/// 上下文标签 + 对象标识（固定 4 字节：类型 << 22 | 实例）
pub fn ctx_objid(number: u8, otype: u16, inst: u32) -> Vec<u8> {
    let mut out = vec![tag_octet(number, true, 4)];
    out.extend_from_slice(&(((otype as u32) << 22) | (inst & 0x3F_FFFF)).to_be_bytes());
    out
}

// =====================================================================
// 应用标签编码（属性值）
// =====================================================================

/// Null（WriteProperty 里表示"松手/放弃优先级"）
// 目前只有单测用到：运行时代码是"解析"Null 而不是"编码"Null；留着是为了
// 后续补 COV / 优先级数组时不至于又得重写一遍编码函数
#[allow(dead_code)]
pub fn app_null() -> Vec<u8> {
    vec![tag_octet(TAG_NULL, false, 0)]
}

/// 布尔
pub fn app_bool(v: bool) -> Vec<u8> {
    vec![tag_octet(TAG_BOOL, false, 1), u8::from(v)]
}

/// 无符号整数（按值收窄到 1~4 字节）
pub fn app_unsigned(v: u32) -> Vec<u8> {
    let len = if v == 0 {
        1
    } else {
        ((32 - v.leading_zeros() as usize) + 7) / 8
    };
    let mut out = head(TAG_UNSIGNED, false, len);
    let be = v.to_be_bytes();
    out.extend_from_slice(&be[4 - len..]);
    out
}

/// 有符号整数
// 同上：运行时值解析走 decode_app_number，编码只给单测与后续写点用
#[allow(dead_code)]
pub fn app_signed(v: i32) -> Vec<u8> {
    let len = if (-128..=127).contains(&v) {
        1
    } else if (-32768..=32767).contains(&v) {
        2
    } else if (-8_388_608..=8_388_607).contains(&v) {
        3
    } else {
        4
    };
    let mut out = head(TAG_SIGNED, false, len);
    out.extend_from_slice(&v.to_be_bytes()[4 - len..]);
    out
}

/// 实数（IEEE754 单精度，4 字节大端）
pub fn app_real(v: f32) -> Vec<u8> {
    let mut out = head(TAG_REAL, false, 4);
    out.extend_from_slice(&v.to_be_bytes());
    out
}

/// 枚举
pub fn app_enum(v: u32) -> Vec<u8> {
    let mut out = app_unsigned(v);
    out[0] = (out[0] & 0x0F) | (TAG_ENUM << 4);
    out
}

/// 位串：`bits` 里每个元素是一个位，未用位数写在第一个字节
pub fn app_bitstr(bits: &[bool]) -> Vec<u8> {
    let bytes = (bits.len() + 7) / 8;
    let unused = (bytes * 8 - bits.len()) as u8;
    let mut out = head(TAG_BITSTR, false, bytes + 1);
    out.push(unused);
    let mut buf = vec![0u8; bytes];
    for (i, b) in bits.iter().enumerate() {
        if *b {
            buf[i / 8] |= 0x80 >> (i % 8);
        }
    }
    out.extend_from_slice(&buf);
    out
}

/// 字符串：按 `bacnet中文编码` 选字符集（v0.12.5）
///
/// 原来的做法是"字符集字节固定 0，正文按 UTF-8 发"。YABE / bacpypes 按 UTF-8 解没问题，
/// 但**不少组态与扫描工具把字符集 0 当 ANSI/Latin-1 解**，中文就成了 `è®¾å¤‡` 这种乱码
/// （现场表现：设备树里 `设备名@点位名` 全是花字）。
///
/// 现在的规则：
/// - 纯 ASCII 一律用字符集 0（ASCII 在 ANSI / UTF-8 里字节相同，怎么解都对）
/// - 含中文时按 `bacnet中文编码` 走：
///   `ucs2`（默认）= 字符集 5 + UTF-16BE 正文，国内外客户端认这个的最多；
///   `utf8` = 字符集 0 + UTF-8 正文（YABE / bacpypes / 组态里手选 UTF-8 的场景）
pub fn app_char(s: &str) -> Vec<u8> {
    // 正文最长 254 字节（长度字段 1 字节），中文按字符边界截断，绝不能切半个字
    const MAX_BODY: usize = 254;
    let (charset, body) = if s.is_ascii() {
        (CHARSET_ANSI, truncate_utf8(s, MAX_BODY))
    } else {
        match text_charset() {
            CHARSET_UCS2 => (CHARSET_UCS2, utf16be(s, MAX_BODY)),
            CHARSET_DBCS => (CHARSET_DBCS, gbk(s, MAX_BODY)),
            _ => (CHARSET_ANSI, truncate_utf8(s, MAX_BODY)),
        }
    };
    // 长度 = 1 字节字符集 + 正文字节
    let len = body.len() + 1;
    let mut head_bytes = if len <= 4 {
        vec![tag_octet(TAG_CHAR, false, len as u8)]
    } else {
        // 字符集串长度超过 4 一律用扩展长度（LAI=5 + 1 字节）
        vec![tag_octet(TAG_CHAR, false, 5), len.min(255) as u8]
    };
    head_bytes.push(charset);
    head_bytes.extend_from_slice(&body);
    head_bytes
}

/// 按字符边界截断 UTF-8，最多 `max` 字节
fn truncate_utf8(s: &str, max: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for ch in s.chars() {
        if out.len() + ch.len_utf8() > max {
            break;
        }
        let mut buf = [0u8; 4];
        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
    }
    out
}

/// GBK（字符集 1，IBM/Microsoft DBCS）：国内组态/扫描工具认这个的最多
///
/// 逐字编码再截断，避免把一个汉字的两个字节切掉一半（半个汉字会被对方显示成乱码）。
fn gbk(s: &str, max: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for ch in s.chars() {
        let mut tmp = [0u8; 4];
        let one = ch.encode_utf8(&mut tmp);
        let (bytes, _, _) = encoding_rs::GBK.encode(one);
        if out.len() + bytes.len() > max {
            break;
        }
        out.extend_from_slice(&bytes);
    }
    out
}

/// UTF-16 大端（UCS-2），最多 `max` 字节；代理对不拆开
fn utf16be(s: &str, max: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for ch in s.chars() {
        let mut buf = [0u16; 2];
        let units = ch.encode_utf16(&mut buf);
        if out.len() + units.len() * 2 > max {
            break;
        }
        for u in units {
            out.extend_from_slice(&u.to_be_bytes());
        }
    }
    out
}

/// 对象标识
pub fn app_objid(otype: u16, inst: u32) -> Vec<u8> {
    let mut out = head(TAG_OBJID, false, 4);
    out.extend_from_slice(&(((otype as u32) << 22) | (inst & 0x3F_FFFF)).to_be_bytes());
    out
}

// =====================================================================
// 标签解码
// =====================================================================

/// 解析一个标签的头
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tag {
    /// 标签号
    pub number: u8,
    /// true = 上下文标签
    pub context: bool,
    /// 长度/值/类型
    pub lvt: u8,
    /// 数据长度（opening/closing 为 0）
    pub len: usize,
    /// 数据起点（相对缓冲区）
    pub data: usize,
    /// 整个标签占用的字节数（含头）
    pub total: usize,
}

/// 读缓冲区 `pos` 处的一个标签；数据不足返回 `None`
pub fn read_tag(buf: &[u8], pos: usize) -> Option<Tag> {
    let first = *buf.get(pos)?;
    let number = first >> 4;
    let context = first & 0x08 != 0;
    let lvt = first & 0x07;
    let mut data = pos + 1;
    let len = match lvt {
        0..=4 => lvt as usize,
        5 => {
            let l = *buf.get(data)? as usize;
            data += 1;
            l
        }
        // 6/7：起止标签，没有数据
        _ => 0,
    };
    if data + len > buf.len() {
        return None;
    }
    Some(Tag {
        number,
        context,
        lvt,
        len,
        data,
        total: data - pos + len,
    })
}

/// 解析应用标签的数值（WriteProperty 的值、Who-Is 的范围都用它）
///
/// 返回 `None` 表示 Null 或无法识别的标签；`Err` 只在数据长度不足时出现。
pub fn decode_app_number(buf: &[u8]) -> Result<Option<f64>, ()> {
    let Some(t) = read_tag(buf, 0) else {
        return Err(());
    };
    if t.context {
        return Err(());
    }
    let d = &buf[t.data..t.data + t.len];
    let num = match t.number {
        TAG_NULL => return Ok(None),
        TAG_BOOL => {
            if t.len != 1 {
                return Err(());
            }
            if d[0] != 0 {
                1.0
            } else {
                0.0
            }
        }
        TAG_UNSIGNED | TAG_ENUM => {
            if t.len < 1 || t.len > 4 {
                return Err(());
            }
            let mut v: u32 = 0;
            for b in d {
                v = (v << 8) | *b as u32;
            }
            v as f64
        }
        TAG_SIGNED => {
            if t.len < 1 || t.len > 4 {
                return Err(());
            }
            let mut v: i32 = if d[0] & 0x80 != 0 { -1 } else { 0 };
            for b in d {
                v = (v << 8) | *b as i32;
            }
            v as f64
        }
        TAG_REAL => {
            if t.len != 4 {
                return Err(());
            }
            f32::from_be_bytes([d[0], d[1], d[2], d[3]]) as f64
        }
        _ => return Ok(None),
    };
    Ok(Some(num))
}

// =====================================================================
// 单测
// =====================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_closing_tag_bytes() {
        // property-value 的包装标签：必须正好是 0x3E / 0x3F
        assert_eq!(opening(3), 0x3E);
        assert_eq!(closing(3), 0x3F);
        assert_eq!(opening(1), 0x1E);
        assert_eq!(closing(1), 0x1F);
    }

    #[test]
    fn context_tag_bytes() {
        // [0] 对象标识（4 字节）、[1] 属性号（1 字节）
        assert_eq!(ctx_objid(0, OT_ANALOG_INPUT, 1)[0], 0x0C);
        assert_eq!(ctx_enum(1, PROP_PRESENT_VALUE), vec![0x19, 85]);
        assert_eq!(ctx_unsigned(2, 3), vec![0x29, 3]);
    }

    #[test]
    fn app_values() {
        assert_eq!(app_real(1.5), vec![0x44, 0x3F, 0xC0, 0x00, 0x00]);
        assert_eq!(app_bool(true), vec![0x11, 1]);
        assert_eq!(app_unsigned(480), vec![0x22, 0x01, 0xE0]);
        assert_eq!(app_unsigned(1), vec![0x21, 0x01]);
        assert_eq!(app_enum(3), vec![0x91, 0x03]);
        assert_eq!(app_signed(-1), vec![0x31, 0xFF]);
        // 4 位状态位：全 0 → 未用 4 位 + 1 字节
        assert_eq!(app_bitstr(&[false; 4]), vec![0x82, 0x04, 0x00]);
        // 对象标识：模拟输入 1 → 0x00000001
        assert_eq!(app_objid(OT_ANALOG_INPUT, 1), vec![0xC4, 0x00, 0x00, 0x00, 0x01]);
    }

    #[test]
    fn char_string_short_and_long() {
        // "abc"：长度 4（字符集 + 3 字节），LVT 直接写 4
        assert_eq!(app_char("abc"), vec![0x74, 0x00, b'a', b'b', b'c']);
        // 长串走扩展长度
        let long = app_char("1234567890");
        assert_eq!(long[0], 0x75);
        assert_eq!(long[1], 11);
        assert_eq!(long[2], 0x00);
    }

    #[test]
    fn decode_numbers() {
        assert_eq!(decode_app_number(&app_real(-2.5)), Ok(Some(-2.5)));
        assert_eq!(decode_app_number(&app_enum(1)), Ok(Some(1.0)));
        assert_eq!(decode_app_number(&app_signed(-7)), Ok(Some(-7.0)));
        assert_eq!(decode_app_number(&app_null()), Ok(None));
    }

    #[test]
    fn read_tag_roundtrip() {
        let buf = ctx_objid(0, OT_DEVICE, 1001);
        let t = read_tag(&buf, 0).unwrap();
        assert_eq!((t.number, t.context, t.len), (0, true, 4));
        assert_eq!(t.total, 5);
        // 数据区就是 类型<<22 | 实例
        let raw = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]);
        assert_eq!(raw >> 22, OT_DEVICE as u32);
        assert_eq!(raw & 0x3F_FFFF, 1001);
    }

    /// v0.12.5：ASCII 用字符集 0；中文默认 UCS-2（UTF-16BE），可切回 UTF-8
    /// 全局字符集是进程级的，用一把锁把这条测试与其它测试隔开
    #[test]
    fn char_string_charset_for_chinese() {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // 纯 ASCII：字符集 0
        let a = app_char("AI-1");
        assert_eq!(a[0], 0x75);
        assert_eq!(a[2], CHARSET_ANSI);

        // 短串（字符集 + 2 字节正文 = 3，走 LVT 短格式）：字符集在 [1]
        set_text_charset(CHARSET_UCS2);
        let one = app_char("温");
        assert_eq!(one[0], 0x73);
        assert_eq!(one[1], CHARSET_UCS2);
        assert_eq!(&one[2..], &[0x6E, 0x29]);

        // 「温度」= U+6E29 U+5EA6 → 6E 29 5E A6（长度 5，走扩展长度）
        set_text_charset(CHARSET_UCS2);
        let u = app_char("温度");
        assert_eq!(u[0], 0x75);
        assert_eq!(u[2], CHARSET_UCS2);
        assert_eq!(&u[3..], &[0x6E, 0x29, 0x5E, 0xA6]);

        // 切到 UTF-8：字符集 0 + UTF-8 正文
        set_text_charset(CHARSET_ANSI);
        let t = app_char("温度");
        assert_eq!(t[2], CHARSET_ANSI);
        assert_eq!(&t[3..], "温度".as_bytes());

        // 切到 GBK：字符集 1 + GBK 正文（「温」= CE C2，「度」= B6 C8）
        set_text_charset(CHARSET_DBCS);
        let g = app_char("温度");
        assert_eq!(g[2], CHARSET_DBCS);
        assert_eq!(&g[3..], &[0xCE, 0xC2, 0xB6, 0xC8]);

        // 超长名字：UCS-2 按偶数截断，长度字段与实际字节数一致
        set_text_charset(CHARSET_UCS2);
        let long = app_char(&"温".repeat(200));
        assert_eq!(long[0], 0x75);
        let len = long[1] as usize; // 扩展长度：字符集 + 正文（正文上限 254 字节）
        assert!(len <= 255, "长度字段是 1 字节，实际 {len}");
        assert_eq!(long.len() - 2, len);
        assert!((len - 1) % 2 == 0, "UCS-2 正文必须是偶数长度");

        set_text_charset(CHARSET_UCS2); // 还原默认，免得影响后面的用例
    }
}
