//! Embedded OFL Noto Sans (see `assets/OFL.txt`). This is not a system font.
//! The whole TTF is written into the PDF as a FontFile2; glyphs are not subsetted.

use std::sync::OnceLock;

const NOTO_SANS_REGULAR: &[u8] = include_bytes!("../assets/NotoSans-Regular.ttf");

pub struct EmbeddedFont {
    bytes: &'static [u8],
    ascent: i32,
    descent: i32,
    bbox: [i32; 4],
    advances: Vec<u16>,
    units_per_em: u16,
    format4: Option<Format4>,
    format12: Vec<Format12Group>,
}

struct Format4 {
    end_code: Vec<u16>,
    start_code: Vec<u16>,
    id_delta: Vec<i16>,
    id_range_offset: Vec<u16>,
    subtable: Vec<u8>,
    range_offset_at: usize,
}

struct Format12Group {
    start: u32,
    end: u32,
    start_glyph: u32,
}

pub fn noto_sans() -> &'static EmbeddedFont {
    static FONT: OnceLock<EmbeddedFont> = OnceLock::new();
    FONT.get_or_init(|| {
        EmbeddedFont::parse(NOTO_SANS_REGULAR).expect("embedded Noto Sans Regular is a valid TTF")
    })
}

impl EmbeddedFont {
    pub fn bytes(&self) -> &'static [u8] {
        self.bytes
    }

    pub fn ascent(&self) -> i32 {
        self.ascent
    }

    pub fn descent(&self) -> i32 {
        self.descent
    }

    pub fn bbox(&self) -> [i32; 4] {
        self.bbox
    }

    pub fn glyph_id(&self, codepoint: u32) -> u16 {
        if codepoint <= 0xFFFF {
            if let Some(format4) = &self.format4 {
                let glyph = format4.glyph(codepoint as u16);
                if glyph != 0 {
                    return glyph;
                }
            }
        }
        self.format12
            .iter()
            .find(|group| codepoint >= group.start && codepoint <= group.end)
            .map(|group| group.start_glyph.wrapping_add(codepoint - group.start))
            .filter(|glyph| *glyph <= u16::MAX as u32)
            .map(|glyph| glyph as u16)
            .unwrap_or(0)
    }

    pub fn width(&self, glyph: u16) -> i32 {
        let advance = self
            .advances
            .get(glyph as usize)
            .copied()
            .unwrap_or(self.units_per_em / 2);
        scale(advance as i32, self.units_per_em)
    }

    fn parse(bytes: &'static [u8]) -> Result<Self, String> {
        let cmap = table(bytes, b"cmap")?;
        let head = table(bytes, b"head")?;
        let hhea = table(bytes, b"hhea")?;
        let hmtx = table(bytes, b"hmtx")?;
        let maxp = table(bytes, b"maxp")?;
        if head.len() < 44 || hhea.len() < 36 || maxp.len() < 6 {
            return Err("font metric tables are truncated".into());
        }
        let units_per_em = read_u16(head, 18)?;
        if units_per_em == 0 {
            return Err("font unitsPerEm is zero".into());
        }
        let num_glyphs = read_u16(maxp, 4)? as usize;
        let num_metrics = read_u16(hhea, 34)? as usize;
        if num_metrics == 0 || hmtx.len() < num_metrics * 4 {
            return Err("hmtx table is truncated".into());
        }
        let mut advances = vec![0u16; num_glyphs.max(num_metrics)];
        let mut last = 0u16;
        for index in 0..num_metrics {
            last = read_u16(hmtx, index * 4)?;
            if index < advances.len() {
                advances[index] = last;
            }
        }
        for advance in advances.iter_mut().skip(num_metrics) {
            *advance = last;
        }
        let (format4, format12) = parse_cmap(cmap)?;
        Ok(Self {
            bytes,
            ascent: scale(read_i16(hhea, 4)? as i32, units_per_em),
            descent: scale(read_i16(hhea, 6)? as i32, units_per_em),
            bbox: [
                scale(read_i16(head, 36)? as i32, units_per_em),
                scale(read_i16(head, 38)? as i32, units_per_em),
                scale(read_i16(head, 40)? as i32, units_per_em),
                scale(read_i16(head, 42)? as i32, units_per_em),
            ],
            advances,
            units_per_em,
            format4,
            format12,
        })
    }
}

impl Format4 {
    fn glyph(&self, code: u16) -> u16 {
        let mut index = 0;
        while index < self.end_code.len() && code > self.end_code[index] {
            index += 1;
        }
        if index >= self.start_code.len() || code < self.start_code[index] {
            return 0;
        }
        if self.id_range_offset[index] == 0 {
            return (code as i32).wrapping_add(self.id_delta[index] as i32) as u16;
        }
        let glyph_at = self.range_offset_at
            + index * 2
            + self.id_range_offset[index] as usize
            + (code - self.start_code[index]) as usize * 2;
        let Some(glyph) = self.subtable.get(glyph_at..glyph_at + 2) else {
            return 0;
        };
        let glyph = u16::from_be_bytes([glyph[0], glyph[1]]);
        if glyph == 0 {
            return 0;
        }
        (glyph as i32).wrapping_add(self.id_delta[index] as i32) as u16
    }
}

fn parse_cmap(cmap: &[u8]) -> Result<(Option<Format4>, Vec<Format12Group>), String> {
    if cmap.len() < 4 {
        return Err("cmap table is truncated".into());
    }
    let count = read_u16(cmap, 2)? as usize;
    let mut format4 = None;
    let mut format12 = Vec::new();
    let mut format4_rank = usize::MAX;
    for index in 0..count {
        let record = 4 + index * 8;
        if cmap.len() < record + 8 {
            return Err("cmap encoding record is truncated".into());
        }
        let platform = read_u16(cmap, record)?;
        let encoding = read_u16(cmap, record + 2)?;
        let offset = read_u32(cmap, record + 4)? as usize;
        let Some(subtable) = cmap.get(offset..) else {
            return Err("cmap subtable offset is outside the table".into());
        };
        if subtable.len() < 2 {
            continue;
        }
        match read_u16(subtable, 0)? {
            4 => {
                let rank = match (platform, encoding) {
                    (3, 1) => 0,
                    (0, _) => 1,
                    _ => 2,
                };
                if rank < format4_rank {
                    format4 = Some(parse_format4(subtable)?);
                    format4_rank = rank;
                }
            }
            12 => format12.extend(parse_format12(subtable)?),
            _ => {}
        }
    }
    if format4.is_none() && format12.is_empty() {
        return Err("font has no Unicode cmap".into());
    }
    Ok((format4, format12))
}

fn parse_format4(subtable: &[u8]) -> Result<Format4, String> {
    if subtable.len() < 14 {
        return Err("cmap format 4 is truncated".into());
    }
    let length = read_u16(subtable, 2)? as usize;
    if subtable.len() < length {
        return Err("cmap format 4 length exceeds the table".into());
    }
    let subtable = subtable[..length].to_vec();
    let seg_count = (read_u16(&subtable, 6)? / 2) as usize;
    let end_at = 14;
    let start_at = end_at + seg_count * 2 + 2;
    let delta_at = start_at + seg_count * 2;
    let range_at = delta_at + seg_count * 2;
    let needed = range_at + seg_count * 2;
    if subtable.len() < needed {
        return Err("cmap format 4 segments are truncated".into());
    }
    let mut end_code = Vec::with_capacity(seg_count);
    let mut start_code = Vec::with_capacity(seg_count);
    let mut id_delta = Vec::with_capacity(seg_count);
    let mut id_range_offset = Vec::with_capacity(seg_count);
    for index in 0..seg_count {
        end_code.push(read_u16(&subtable, end_at + index * 2)?);
        start_code.push(read_u16(&subtable, start_at + index * 2)?);
        id_delta.push(read_i16(&subtable, delta_at + index * 2)?);
        id_range_offset.push(read_u16(&subtable, range_at + index * 2)?);
    }
    Ok(Format4 {
        end_code,
        start_code,
        id_delta,
        id_range_offset,
        subtable,
        range_offset_at: range_at,
    })
}

fn parse_format12(subtable: &[u8]) -> Result<Vec<Format12Group>, String> {
    if subtable.len() < 16 {
        return Err("cmap format 12 is truncated".into());
    }
    let length = read_u32(subtable, 4)? as usize;
    if subtable.len() < length {
        return Err("cmap format 12 length exceeds the table".into());
    }
    let groups = read_u32(subtable, 12)? as usize;
    if length < 16 + groups * 12 {
        return Err("cmap format 12 groups are truncated".into());
    }
    let mut parsed = Vec::with_capacity(groups);
    for index in 0..groups {
        let at = 16 + index * 12;
        parsed.push(Format12Group {
            start: read_u32(subtable, at)?,
            end: read_u32(subtable, at + 4)?,
            start_glyph: read_u32(subtable, at + 8)?,
        });
    }
    Ok(parsed)
}

fn table<'a>(font: &'a [u8], tag: &[u8; 4]) -> Result<&'a [u8], String> {
    if font.len() < 12 {
        return Err("font file is truncated".into());
    }
    let count = read_u16(font, 4)? as usize;
    for index in 0..count {
        let entry = 12 + index * 16;
        let Some(record) = font.get(entry..entry + 16) else {
            return Err("font table directory is truncated".into());
        };
        if &record[0..4] == tag {
            let offset = u32::from_be_bytes(record[8..12].try_into().unwrap()) as usize;
            let length = u32::from_be_bytes(record[12..16].try_into().unwrap()) as usize;
            return font
                .get(offset..offset + length)
                .ok_or_else(|| format!("font table {} is outside the file", tag_name(tag)));
        }
    }
    Err(format!("font is missing the {} table", tag_name(tag)))
}

fn tag_name(tag: &[u8; 4]) -> String {
    String::from_utf8_lossy(tag).into_owned()
}

fn scale(value: i32, units_per_em: u16) -> i32 {
    value * 1000 / units_per_em as i32
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, String> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| "unexpected end of font table".to_string())?;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_i16(bytes: &[u8], offset: usize) -> Result<i16, String> {
    Ok(read_u16(bytes, offset)? as i16)
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, String> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| "unexpected end of font table".to_string())?;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[cfg(test)]
mod tests {
    use super::noto_sans;

    #[test]
    fn noto_sans_covers_vietnamese_letters() {
        let font = noto_sans();
        for character in ['N', 'g', 'à', 'y', 'đ', 'ơ', 'ư', 'ă', ' ', '1'] {
            assert_ne!(
                font.glyph_id(character as u32),
                0,
                "missing glyph for {character}"
            );
        }
        assert!(font.bytes().starts_with(&[0x00, 0x01, 0x00, 0x00]));
        assert!(font.width(font.glyph_id('N' as u32)) > 0);
    }
}
