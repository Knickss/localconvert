use std::collections::HashMap;
use std::io::{Cursor, Read};

use crate::engines::text_util::{inlines_have_visible_content, normalize_inlines, read_all_bytes};
use crate::engines::{ConversionContext, DocumentReader, ReadSeek};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::DocFormat;
use crate::ir::{
    Block, DocumentIR, DocumentMeta, Inline, ListItem, ListKind, TableBlock, TableCell, TableRow,
    TextStyle,
};

const F_ENCRYPTED: u16 = 0x0100;
const F_WHICH_TBL_STM: u16 = 0x0200;
const W_IDENT_WORD97: u16 = 0xA5EC;
const W_IDENT_WORD6: u16 = 0xA5DC;
const W_IDENT_WORD_MAC: u16 = 0xA699;
const FKP_PAGE_SIZE: usize = 512;

pub struct DocReader;

impl DocumentReader for DocReader {
    fn format(&self) -> DocFormat {
        DocFormat::Doc
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<DocumentIR> {
        let bytes = read_all_bytes(input, ctx.cancel)?;
        ctx.cancel.check()?;

        let mut comp = cfb::OpenOptions::new()
            .open_with(Cursor::new(bytes))
            .map_err(|err| ToolkitError::MalformedDocument {
                format: DocFormat::Doc,
                reason: format!("Invalid OLE2 compound document: {err}"),
            })?;

        let word_doc = read_stream_ci(&mut comp, "WordDocument").ok_or_else(|| {
            ToolkitError::MalformedDocument {
                format: DocFormat::Doc,
                reason: "Missing WordDocument stream in OLE2 container".to_string(),
            }
        })?;

        if word_doc.len() < 32 {
            return Err(ToolkitError::MalformedDocument {
                format: DocFormat::Doc,
                reason: "WordDocument stream is too short for a valid FIB header".to_string(),
            });
        }

        let w_ident = read_u16_le(&word_doc, 0).unwrap_or(0);
        if !matches!(w_ident, W_IDENT_WORD97 | W_IDENT_WORD6 | W_IDENT_WORD_MAC) {
            return Err(ToolkitError::MalformedDocument {
                format: DocFormat::Doc,
                reason: format!("Unrecognized Word FIB signature (0x{w_ident:04X})"),
            });
        }

        let flags = read_u16_le(&word_doc, 0x000A).unwrap_or(0);
        if (flags & F_ENCRYPTED) != 0 {
            return Err(ToolkitError::MalformedDocument {
                format: DocFormat::Doc,
                reason: "The legacy Word (.doc) document is encrypted or password-protected"
                    .to_string(),
            });
        }

        let mut meta = DocumentMeta {
            source_format: Some(DocFormat::Doc),
            ..DocumentMeta::default()
        };
        if let Some(summary) = read_stream_ci(&mut comp, "\u{0005}SummaryInformation") {
            parse_summary_information(&summary, &mut meta);
        }

        let table_stream_name = if (flags & F_WHICH_TBL_STM) != 0 {
            "1Table"
        } else {
            "0Table"
        };
        let fallback_table_name = if table_stream_name == "1Table" {
            "0Table"
        } else {
            "1Table"
        };
        let table_stream = read_stream_ci(&mut comp, table_stream_name)
            .or_else(|| read_stream_ci(&mut comp, fallback_table_name))
            .unwrap_or_default();

        let fib = parse_fib_ranges(&word_doc);
        let heading_styles = fib
            .stsh
            .and_then(|(fc, lcb)| slice_checked(&table_stream, fc, lcb))
            .map(parse_stsh_heading_styles)
            .unwrap_or_default();

        let papx_runs = fib
            .plcfbte_papx
            .and_then(|(fc, lcb)| slice_checked(&table_stream, fc, lcb))
            .map(|plc| parse_papx_fkps(&word_doc, plc, &heading_styles))
            .unwrap_or_default();

        let chpx_runs = fib
            .plcfbte_chpx
            .and_then(|(fc, lcb)| slice_checked(&table_stream, fc, lcb))
            .map(|plc| parse_chpx_fkps(&word_doc, plc))
            .unwrap_or_default();

        let mut doc_chars = if w_ident == W_IDENT_WORD97 {
            fib.clx
                .and_then(|(fc, lcb)| slice_checked(&table_stream, fc, lcb))
                .and_then(|clx| decode_piece_table(&word_doc, clx, ctx.cancel).ok())
                .filter(|chars| !chars.is_empty())
                .unwrap_or_else(|| fallback_linear_decode(&word_doc, fib.fc_min, fib.fc_mac))
        } else {
            fallback_linear_decode(&word_doc, fib.fc_min, fib.fc_mac)
        };

        if fib.ccp_text > 0 && (fib.ccp_text as usize) < doc_chars.len() {
            doc_chars.truncate(fib.ccp_text as usize);
        }

        ctx.cancel.check()?;
        let blocks = build_blocks_from_doc_chars(&doc_chars, &papx_runs, &chpx_runs);
        Ok(DocumentIR { meta, blocks })
    }
}

#[derive(Debug, Default)]
struct FibRanges {
    fc_min: u32,
    fc_mac: u32,
    ccp_text: u32,
    stsh: Option<(u32, u32)>,
    plcfbte_chpx: Option<(u32, u32)>,
    plcfbte_papx: Option<(u32, u32)>,
    clx: Option<(u32, u32)>,
}

fn parse_fib_ranges(word_doc: &[u8]) -> FibRanges {
    let mut ranges = FibRanges {
        fc_min: read_u32_le(word_doc, 0x0018).unwrap_or(0),
        fc_mac: read_u32_le(word_doc, 0x001C).unwrap_or(0),
        ..FibRanges::default()
    };

    let Some(csw) = read_u16_le(word_doc, 0x0020) else {
        return ranges;
    };
    let Some(lw_pos) = 0x0022usize.checked_add(usize::from(csw) * 2) else {
        return ranges;
    };
    let Some(cslw) = read_u16_le(word_doc, lw_pos) else {
        return ranges;
    };
    let lw_base = lw_pos + 2;
    if cslw >= 4 {
        ranges.ccp_text = read_u32_le(word_doc, lw_base + 12).unwrap_or(0);
    }

    let Some(fc_count_pos) = lw_base.checked_add(usize::from(cslw) * 4) else {
        return ranges;
    };
    let Some(cb_rg_fc_lcb) = read_u16_le(word_doc, fc_count_pos) else {
        return ranges;
    };
    let fc_base = fc_count_pos + 2;
    let count = usize::from(cb_rg_fc_lcb);

    let read_pair = |idx: usize| -> Option<(u32, u32)> {
        if idx >= count {
            return None;
        }
        let off = fc_base.checked_add(idx * 8)?;
        let fc = read_u32_le(word_doc, off)?;
        let lcb = read_u32_le(word_doc, off + 4)?;
        (lcb > 0).then_some((fc, lcb))
    };

    ranges.stsh = read_pair(1);
    ranges.plcfbte_chpx = read_pair(12);
    ranges.plcfbte_papx = read_pair(13);
    ranges.clx = read_pair(33);
    ranges
}

#[derive(Debug, Clone, Copy)]
struct DocChar {
    ch: char,
    fc: u32,
}

fn decode_piece_table(
    word_doc: &[u8],
    clx: &[u8],
    cancel: &crate::engines::CancellationToken,
) -> ToolkitResult<Vec<DocChar>> {
    let mut pos = 0usize;
    while pos < clx.len() {
        cancel.check()?;
        let clxt = clx[pos];
        pos += 1;
        match clxt {
            0x01 => {
                // Prc block: 2-byte length + GrpPrl.
                let Some(cb) = read_u16_le(clx, pos) else {
                    return Ok(Vec::new());
                };
                pos = pos.saturating_add(2 + usize::from(cb));
            }
            0x02 => {
                // Pcdt block: 4-byte length + PlcPcd.
                let Some(lcb) = read_u32_le(clx, pos) else {
                    return Ok(Vec::new());
                };
                pos += 4;
                let Some(plc) = slice_checked(clx, pos as u32, lcb) else {
                    return Ok(Vec::new());
                };
                if plc.len() < 16 || (plc.len() - 4) % 12 != 0 {
                    return Ok(Vec::new());
                }
                let piece_count = (plc.len() - 4) / 12;
                let pcd_base = (piece_count + 1) * 4;
                let mut chars = Vec::new();

                for i in 0..piece_count {
                    cancel.check()?;
                    let cp_start = read_u32_le(plc, i * 4).unwrap_or(0);
                    let cp_end = read_u32_le(plc, (i + 1) * 4).unwrap_or(cp_start);
                    if cp_end <= cp_start {
                        continue;
                    }
                    let char_count = (cp_end - cp_start) as usize;
                    let pcd_off = pcd_base + i * 8;
                    let Some(fc_raw) = read_u32_le(plc, pcd_off + 2) else {
                        break;
                    };

                    if (fc_raw & 0x4000_0000) != 0 {
                        let byte_offset = ((fc_raw & !0x4000_0000) / 2) as usize;
                        let end = byte_offset.saturating_add(char_count).min(word_doc.len());
                        if byte_offset >= end {
                            continue;
                        }
                        for (k, &byte) in word_doc[byte_offset..end].iter().enumerate() {
                            let ch = decode_cp1252_byte(byte);
                            chars.push(DocChar {
                                ch,
                                fc: (byte_offset + k) as u32,
                            });
                        }
                    } else {
                        let byte_offset = (fc_raw & 0x3FFF_FFFF) as usize;
                        let byte_len = char_count.saturating_mul(2);
                        let end = byte_offset.saturating_add(byte_len).min(word_doc.len());
                        if byte_offset >= end {
                            continue;
                        }
                        let units: Vec<u16> = word_doc[byte_offset..end]
                            .chunks_exact(2)
                            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                            .collect();
                        let mut u = 0usize;
                        while u < units.len() {
                            let code = units[u];
                            let fc = (byte_offset + u * 2) as u32;
                            if (0xD800..=0xDBFF).contains(&code) && u + 1 < units.len() {
                                let low = units[u + 1];
                                if (0xDC00..=0xDFFF).contains(&low) {
                                    let combined = 0x10000
                                        + (((code as u32 - 0xD800) << 10)
                                            | (low as u32 - 0xDC00));
                                    if let Some(ch) = char::from_u32(combined) {
                                        chars.push(DocChar { ch, fc });
                                    }
                                    u += 2;
                                    continue;
                                }
                            }
                            let ch = char::from_u32(code as u32)
                                .unwrap_or(char::REPLACEMENT_CHARACTER);
                            chars.push(DocChar { ch, fc });
                            u += 1;
                        }
                    }
                }
                return Ok(chars);
            }
            _ => break,
        }
    }
    Ok(Vec::new())
}

fn fallback_linear_decode(word_doc: &[u8], fc_min: u32, fc_mac: u32) -> Vec<DocChar> {
    let start = (fc_min as usize).min(word_doc.len());
    let end = (fc_mac as usize).min(word_doc.len());
    if start >= end {
        return Vec::new();
    }
    word_doc[start..end]
        .iter()
        .enumerate()
        .map(|(k, &b)| DocChar {
            ch: decode_cp1252_byte(b),
            fc: (start + k) as u32,
        })
        .collect()
}

fn decode_cp1252_byte(byte: u8) -> char {
    if byte < 0x80 {
        return byte as char;
    }
    let single = [byte];
    let (decoded, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(&single);
    decoded.chars().next().unwrap_or(char::REPLACEMENT_CHARACTER)
}

#[derive(Debug, Clone, Default)]
struct PapProps {
    heading_level: Option<u8>,
    in_table: bool,
    is_ttp: bool,
    ilvl: Option<u8>,
    ilfo: Option<u16>,
}

#[derive(Debug, Clone)]
struct PapRun {
    fc_start: u32,
    fc_end: u32,
    props: PapProps,
}

#[derive(Debug, Clone)]
struct ChpRun {
    fc_start: u32,
    fc_end: u32,
    style: TextStyle,
}

fn parse_stsh_heading_styles(stsh: &[u8]) -> HashMap<u16, u8> {
    let mut headings = HashMap::new();
    let Some(cb_stshi) = read_u16_le(stsh, 0) else {
        return headings;
    };
    let mut pos = 2usize + usize::from(cb_stshi);
    if cb_stshi < 4 {
        return headings;
    }
    let cstd = read_u16_le(stsh, 2).unwrap_or(0) as usize;
    let cb_std_base = read_u16_le(stsh, 4).unwrap_or(0) as usize;
    if cb_std_base < 2 {
        return headings;
    }

    for istd in 0..cstd {
        let Some(cb_std) = read_u16_le(stsh, pos) else {
            break;
        };
        pos += 2;
        if cb_std == 0 {
            continue;
        }
        let end = pos.saturating_add(usize::from(cb_std));
        if end > stsh.len() {
            break;
        }
        let std_bytes = &stsh[pos..end];
        pos = end;

        if cb_std_base < std_bytes.len() {
            if let Some(name_len) = read_u16_le(std_bytes, cb_std_base) {
                let name_start = cb_std_base + 2;
                let name_end = name_start.saturating_add(usize::from(name_len) * 2);
                if name_end <= std_bytes.len() {
                    let units: Vec<u16> = std_bytes[name_start..name_end]
                        .chunks_exact(2)
                        .map(|p| u16::from_le_bytes([p[0], p[1]]))
                        .collect();
                    let name = String::from_utf16_lossy(&units);
                    let compact: String = name
                        .to_ascii_lowercase()
                        .chars()
                        .filter(|c| c.is_ascii_alphanumeric())
                        .collect();
                    let lvl = match compact.as_str() {
                        "heading1" | "title" => Some(1),
                        "heading2" | "subtitle" => Some(2),
                        "heading3" => Some(3),
                        "heading4" => Some(4),
                        "heading5" => Some(5),
                        "heading6" | "heading7" | "heading8" | "heading9" => Some(6),
                        _ => None,
                    };
                    if let Some(lvl) = lvl {
                        headings.insert(istd as u16, lvl);
                    }
                }
            }
        }
    }
    headings
}

fn parse_papx_fkps(
    word_doc: &[u8],
    plc: &[u8],
    stsh_headings: &HashMap<u16, u8>,
) -> Vec<PapRun> {
    let mut runs = Vec::new();
    if plc.len() < 12 || (plc.len() - 4) % 8 != 0 {
        return runs;
    }
    let count = (plc.len() - 4) / 8;
    let bte_base = (count + 1) * 4;

    for i in 0..count {
        let Some(pn) = read_u32_le(plc, bte_base + i * 4) else {
            continue;
        };
        let page_off = (pn as usize).saturating_mul(FKP_PAGE_SIZE);
        let Some(page) = word_doc.get(page_off..page_off + FKP_PAGE_SIZE) else {
            continue;
        };
        let crun = page[511] as usize;
        let rgbx_base = (crun + 1) * 4;
        if rgbx_base + crun * 13 > 511 {
            continue;
        }
        for r in 0..crun {
            let fc_start = read_u32_le(page, r * 4).unwrap_or(0);
            let fc_end = read_u32_le(page, (r + 1) * 4).unwrap_or(fc_start);
            if fc_end <= fc_start {
                continue;
            }
            let b_offset = page[rgbx_base + r * 13] as usize;
            let mut props = PapProps::default();
            if b_offset > 0 {
                let pos = b_offset * 2;
                if pos < 511 {
                    let cb = page[pos] as usize;
                    let (grp_start, grp_len) = if cb == 0 {
                        if pos + 1 < 511 {
                            (pos + 2, (page[pos + 1] as usize) * 2)
                        } else {
                            (0, 0)
                        }
                    } else {
                        (pos + 1, cb * 2 - 1)
                    };
                    if grp_len >= 2 && grp_start + grp_len <= 511 {
                        let grp = &page[grp_start..grp_start + grp_len];
                        let istd = u16::from_le_bytes([grp[0], grp[1]]);
                        if (1..=9).contains(&istd) {
                            props.heading_level = Some((istd as u8).min(6));
                        } else if let Some(&lvl) = stsh_headings.get(&istd) {
                            props.heading_level = Some(lvl);
                        }
                        apply_pap_sprms(&grp[2..], &mut props);
                    }
                }
            }
            runs.push(PapRun {
                fc_start,
                fc_end,
                props,
            });
        }
    }
    runs
}

fn parse_chpx_fkps(word_doc: &[u8], plc: &[u8]) -> Vec<ChpRun> {
    let mut runs = Vec::new();
    if plc.len() < 12 || (plc.len() - 4) % 8 != 0 {
        return runs;
    }
    let count = (plc.len() - 4) / 8;
    let bte_base = (count + 1) * 4;

    for i in 0..count {
        let Some(pn) = read_u32_le(plc, bte_base + i * 4) else {
            continue;
        };
        let page_off = (pn as usize).saturating_mul(FKP_PAGE_SIZE);
        let Some(page) = word_doc.get(page_off..page_off + FKP_PAGE_SIZE) else {
            continue;
        };
        let crun = page[511] as usize;
        let rgb_base = (crun + 1) * 4;
        if rgb_base + crun > 511 {
            continue;
        }
        for r in 0..crun {
            let fc_start = read_u32_le(page, r * 4).unwrap_or(0);
            let fc_end = read_u32_le(page, (r + 1) * 4).unwrap_or(fc_start);
            if fc_end <= fc_start {
                continue;
            }
            let b_offset = page[rgb_base + r] as usize;
            let mut style = TextStyle::default();
            if b_offset > 0 {
                let pos = b_offset * 2;
                if pos < 511 {
                    let cb = page[pos] as usize;
                    if pos + 1 + cb <= 511 {
                        apply_chp_sprms(&page[pos + 1..pos + 1 + cb], &mut style);
                    }
                }
            }
            if style != TextStyle::default() {
                runs.push(ChpRun {
                    fc_start,
                    fc_end,
                    style,
                });
            }
        }
    }
    runs
}

fn sprm_operand_len(sprm: u16, rest: &[u8]) -> Option<(usize, usize)> {
    let spra = (sprm >> 13) & 0x07;
    match spra {
        0 | 1 => Some((0, 1)),
        2 | 4 | 5 => Some((0, 2)),
        3 => Some((0, 4)),
        7 => Some((0, 3)),
        6 => {
            if sprm == 0xD608 {
                let len = read_u16_le(rest, 0)? as usize + 1;
                Some((2, len.saturating_sub(2)))
            } else {
                let len = *rest.first()? as usize;
                Some((1, len))
            }
        }
        _ => None,
    }
}

fn apply_pap_sprms(grp: &[u8], props: &mut PapProps) {
    let mut pos = 0usize;
    while pos + 2 <= grp.len() {
        let sprm = u16::from_le_bytes([grp[pos], grp[pos + 1]]);
        pos += 2;
        let Some((hdr, len)) = sprm_operand_len(sprm, &grp[pos..]) else {
            break;
        };
        let op_start = pos + hdr;
        let op_end = op_start.saturating_add(len);
        if op_end > grp.len() {
            break;
        }
        let operand = &grp[op_start..op_end];
        match sprm {
            0x2640 => {
                // sprmPOutLvl
                if let Some(&lvl) = operand.first() {
                    if lvl <= 8 {
                        props.heading_level = Some((lvl + 1).min(6));
                    }
                }
            }
            0x2416 => {
                // sprmPFInTable
                if let Some(&v) = operand.first() {
                    props.in_table = v != 0;
                }
            }
            0x2417 => {
                // sprmPFTtp
                if let Some(&v) = operand.first() {
                    props.is_ttp = v != 0;
                }
            }
            0x260A => {
                // sprmPIlvl
                props.ilvl = operand.first().copied();
            }
            0x460B => {
                // sprmPIlfo
                props.ilfo = read_u16_le(operand, 0).filter(|&v| v > 0);
            }
            _ => {}
        }
        pos = op_end;
    }
}

fn apply_chp_sprms(grp: &[u8], style: &mut TextStyle) {
    let mut pos = 0usize;
    while pos + 2 <= grp.len() {
        let sprm = u16::from_le_bytes([grp[pos], grp[pos + 1]]);
        pos += 2;
        let Some((hdr, len)) = sprm_operand_len(sprm, &grp[pos..]) else {
            break;
        };
        let op_start = pos + hdr;
        let op_end = op_start.saturating_add(len);
        if op_end > grp.len() {
            break;
        }
        let operand = &grp[op_start..op_end];
        match sprm {
            0x0835 => style.bold = operand.first().copied().unwrap_or(0) == 1,
            0x0836 => style.italic = operand.first().copied().unwrap_or(0) == 1,
            0x0837 => style.strikethrough = operand.first().copied().unwrap_or(0) == 1,
            0x2A53 => style.strikethrough = operand.first().copied().unwrap_or(0) != 0,
            0x2A3E => style.underline = operand.first().copied().unwrap_or(0) != 0,
            0x2A48 => match operand.first().copied().unwrap_or(0) {
                1 => {
                    style.superscript = true;
                    style.subscript = false;
                }
                2 => {
                    style.subscript = true;
                    style.superscript = false;
                }
                _ => {
                    style.superscript = false;
                    style.subscript = false;
                }
            },
            _ => {}
        }
        pos = op_end;
    }
}

fn lookup_pap(pap_runs: &[PapRun], fc: u32) -> PapProps {
    pap_runs
        .iter()
        .find(|r| fc >= r.fc_start && fc < r.fc_end)
        .map(|r| r.props.clone())
        .unwrap_or_default()
}

fn lookup_chp(chp_runs: &[ChpRun], fc: u32) -> TextStyle {
    chp_runs
        .iter()
        .find(|r| fc >= r.fc_start && fc < r.fc_end)
        .map(|r| r.style)
        .unwrap_or_default()
}

#[derive(Debug)]
struct DocField {
    in_result: bool,
    instr: String,
    result_inlines: Vec<Inline>,
}

#[derive(Debug)]
enum DocStreamItem {
    Block(Block),
    Paragraph {
        inlines: Vec<Inline>,
        props: PapProps,
    },
}

fn build_blocks_from_doc_chars(
    chars: &[DocChar],
    pap_runs: &[PapRun],
    chp_runs: &[ChpRun],
) -> Vec<Block> {
    let mut items: Vec<DocStreamItem> = Vec::new();
    let mut current_inlines: Vec<Inline> = Vec::new();
    let mut current_fc: Option<u32> = None;
    let mut field_stack: Vec<DocField> = Vec::new();

    let push_inline =
        |inline: Inline, inlines: &mut Vec<Inline>, fields: &mut [DocField]| {
            if let Some(top) = fields.last_mut() {
                if top.in_result {
                    top.result_inlines.push(inline);
                }
            } else {
                inlines.push(inline);
            }
        };

    let push_char =
        |ch: char, style: TextStyle, inlines: &mut Vec<Inline>, fields: &mut Vec<DocField>| {
            if let Some(top) = fields.last_mut() {
                if !top.in_result {
                    top.instr.push(ch);
                    return;
                }
            }
            push_inline(
                Inline::Text {
                    text: ch.to_string(),
                    style,
                },
                inlines,
                fields,
            );
        };

    // Track in-progress table rows when encountering \x07 cell delimiters.
    let mut table_rows: Vec<TableRow> = Vec::new();
    let mut current_row_cells: Vec<TableCell> = Vec::new();
    let mut current_cell_blocks: Vec<Block> = Vec::new();

    let flush_table = |table_rows: &mut Vec<TableRow>, items: &mut Vec<DocStreamItem>| {
        if !table_rows.is_empty() {
            let rows = std::mem::take(table_rows);
            items.push(DocStreamItem::Block(Block::Table(TableBlock {
                headers: Vec::new(),
                rows,
                alignments: Vec::new(),
            })));
        }
    };

    for &dc in chars {
        if current_fc.is_none() {
            current_fc = Some(dc.fc);
        }
        match dc.ch {
            '\x13' => {
                field_stack.push(DocField {
                    in_result: false,
                    instr: String::new(),
                    result_inlines: Vec::new(),
                });
            }
            '\x14' => {
                if let Some(top) = field_stack.last_mut() {
                    top.in_result = true;
                }
            }
            '\x15' => {
                if let Some(field) = field_stack.pop() {
                    if let Some(url) = extract_doc_hyperlink(&field.instr) {
                        let text = normalize_inlines(field.result_inlines);
                        push_inline(
                            Inline::Link {
                                text,
                                url,
                                title: None,
                            },
                            &mut current_inlines,
                            &mut field_stack,
                        );
                    } else if field.in_result {
                        for inline in field.result_inlines {
                            push_inline(inline, &mut current_inlines, &mut field_stack);
                        }
                    }
                }
            }
            '\x0B' => {
                push_inline(Inline::LineBreak, &mut current_inlines, &mut field_stack);
            }
            '\x0C' => {
                let props = current_fc
                    .map(|fc| lookup_pap(pap_runs, fc))
                    .unwrap_or_default();
                let inlines = normalize_inlines(std::mem::take(&mut current_inlines));
                if inlines_have_visible_content(&inlines) {
                    flush_table(&mut table_rows, &mut items);
                    items.push(DocStreamItem::Paragraph { inlines, props });
                }
                flush_table(&mut table_rows, &mut items);
                items.push(DocStreamItem::Block(Block::PageBreak));
                current_fc = None;
            }
            '\x07' => {
                let props = lookup_pap(pap_runs, dc.fc);
                let inlines = normalize_inlines(std::mem::take(&mut current_inlines));
                if inlines_have_visible_content(&inlines) {
                    current_cell_blocks.push(Block::Paragraph(inlines));
                }
                if props.is_ttp || (!props.in_table && current_cell_blocks.is_empty() && !current_row_cells.is_empty()) {
                    table_rows.push(TableRow {
                        cells: std::mem::take(&mut current_row_cells),
                    });
                    current_cell_blocks.clear();
                } else if props.in_table || !current_cell_blocks.is_empty() || !current_row_cells.is_empty() {
                    current_row_cells.push(TableCell {
                        blocks: std::mem::take(&mut current_cell_blocks),
                        is_header: false,
                        colspan: 1,
                        rowspan: 1,
                    });
                }
                current_fc = None;
            }
            '\r' => {
                let props = current_fc
                    .map(|fc| lookup_pap(pap_runs, fc))
                    .unwrap_or_else(|| lookup_pap(pap_runs, dc.fc));
                let inlines = normalize_inlines(std::mem::take(&mut current_inlines));
                if props.in_table {
                    if inlines_have_visible_content(&inlines) {
                        current_cell_blocks.push(Block::Paragraph(inlines));
                    }
                } else {
                    if !current_row_cells.is_empty() || !current_cell_blocks.is_empty() {
                        if !current_cell_blocks.is_empty() {
                            current_row_cells.push(TableCell {
                                blocks: std::mem::take(&mut current_cell_blocks),
                                is_header: false,
                                colspan: 1,
                                rowspan: 1,
                            });
                        }
                        if !current_row_cells.is_empty() {
                            table_rows.push(TableRow {
                                cells: std::mem::take(&mut current_row_cells),
                            });
                        }
                    }
                    flush_table(&mut table_rows, &mut items);
                    if inlines_have_visible_content(&inlines) {
                        items.push(DocStreamItem::Paragraph { inlines, props });
                    }
                }
                current_fc = None;
            }
            '\n' => {
                // Usually paired after \r; ignore standalone LF noise.
            }
            // Strip legacy Word binary control/anchor bytes while preserving tabs and printable text.
            '\x00'..='\x08' | '\x0E'..='\x12' | '\x16'..='\x1F' => {}
            ch => {
                let style = lookup_chp(chp_runs, dc.fc);
                push_char(ch, style, &mut current_inlines, &mut field_stack);
            }
        }
    }

    // Flush trailing table or paragraph content.
    if !current_inlines.is_empty() {
        let props = current_fc
            .map(|fc| lookup_pap(pap_runs, fc))
            .unwrap_or_default();
        let inlines = normalize_inlines(std::mem::take(&mut current_inlines));
        if inlines_have_visible_content(&inlines) {
            if !current_row_cells.is_empty() || props.in_table {
                current_cell_blocks.push(Block::Paragraph(inlines));
            } else {
                flush_table(&mut table_rows, &mut items);
                items.push(DocStreamItem::Paragraph { inlines, props });
            }
        }
    }
    if !current_cell_blocks.is_empty() {
        current_row_cells.push(TableCell {
            blocks: std::mem::take(&mut current_cell_blocks),
            is_header: false,
            colspan: 1,
            rowspan: 1,
        });
    }
    if !current_row_cells.is_empty() {
        table_rows.push(TableRow {
            cells: std::mem::take(&mut current_row_cells),
        });
    }
    flush_table(&mut table_rows, &mut items);

    // Group list paragraphs cleanly.
    let mut blocks = Vec::new();
    let mut idx = 0usize;
    while idx < items.len() {
        match &items[idx] {
            DocStreamItem::Block(b) => {
                blocks.push(b.clone());
                idx += 1;
            }
            DocStreamItem::Paragraph {
                props: PapProps { ilfo: Some(_), .. },
                ..
            } => {
                let mut list_items = Vec::new();
                while let Some(DocStreamItem::Paragraph {
                    inlines,
                    props: PapProps { ilfo: Some(_), .. },
                }) = items.get(idx)
                {
                    list_items.push(ListItem::from_inlines(inlines.clone()));
                    idx += 1;
                }
                blocks.push(Block::List {
                    kind: ListKind::Unordered,
                    items: list_items,
                });
            }
            DocStreamItem::Paragraph { inlines, props } => {
                if let Some(level) = props.heading_level {
                    blocks.push(Block::Heading {
                        level,
                        inlines: inlines.clone(),
                    });
                } else {
                    blocks.push(Block::Paragraph(inlines.clone()));
                }
                idx += 1;
            }
        }
    }
    blocks
}

fn extract_doc_hyperlink(instr: &str) -> Option<String> {
    let trimmed = instr.trim();
    let upper = trimmed.to_ascii_uppercase();
    let idx = upper.find("HYPERLINK")?;
    let rest = trimmed[idx + "HYPERLINK".len()..].trim();
    if let Some(after_quote) = rest.strip_prefix('"') {
        let end = after_quote.find('"')?;
        return Some(after_quote[..end].to_string());
    }
    let first = rest.split_whitespace().next()?;
    if !first.is_empty() && !first.starts_with('\\') {
        Some(first.to_string())
    } else {
        None
    }
}

fn read_stream_ci<F: Read + std::io::Seek>(
    comp: &mut cfb::CompoundFile<F>,
    target_name: &str,
) -> Option<Vec<u8>> {
    let direct = format!("/{target_name}");
    if let Ok(mut stream) = comp.open_stream(&direct) {
        let mut buf = Vec::new();
        if stream.read_to_end(&mut buf).is_ok() {
            return Some(buf);
        }
    }
    let target_lower = target_name.to_ascii_lowercase();
    let matched_path = comp
        .read_root_storage()
        .find(|entry| entry.name().to_ascii_lowercase() == target_lower)
        .map(|entry| entry.path().to_path_buf())?;
    let mut stream = comp.open_stream(matched_path).ok()?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn parse_summary_information(data: &[u8], meta: &mut DocumentMeta) {
    // Minimal OLE PropertySetStream reader for title (2), subject (3), author (4).
    if data.len() < 48 {
        return;
    }
    let byte_order = read_u16_le(data, 0).unwrap_or(0);
    if byte_order != 0xFFFE {
        return;
    }
    let num_sets = read_u32_le(data, 24).unwrap_or(0);
    if num_sets == 0 {
        return;
    }
    let Some(section_off) = read_u32_le(data, 44).map(|v| v as usize) else {
        return;
    };
    let Some(section) = data.get(section_off..) else {
        return;
    };
    let prop_count = read_u32_le(section, 4).unwrap_or(0) as usize;
    for i in 0..prop_count.min(64) {
        let entry_off = 8 + i * 8;
        let Some(prop_id) = read_u32_le(section, entry_off) else {
            break;
        };
        let Some(val_off) = read_u32_le(section, entry_off + 4).map(|v| v as usize) else {
            break;
        };
        if !matches!(prop_id, 2 | 3 | 4) {
            continue;
        }
        let Some(vt) = read_u32_le(section, val_off) else {
            continue;
        };
        let value = match vt {
            30 => {
                // VT_LPSTR
                let Some(len) = read_u32_le(section, val_off + 4).map(|v| v as usize) else {
                    continue;
                };
                section
                    .get(val_off + 8..val_off + 8 + len)
                    .map(|raw| {
                        let trimmed = raw.split(|&b| b == 0).next().unwrap_or(raw);
                        let (s, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(trimmed);
                        s.trim().to_string()
                    })
            }
            31 => {
                // VT_LPWSTR
                let Some(chars) = read_u32_le(section, val_off + 4).map(|v| v as usize) else {
                    continue;
                };
                section
                    .get(val_off + 8..val_off + 8 + chars.saturating_mul(2))
                    .map(|raw| {
                        let units: Vec<u16> = raw
                            .chunks_exact(2)
                            .map(|p| u16::from_le_bytes([p[0], p[1]]))
                            .take_while(|&u| u != 0)
                            .collect();
                        String::from_utf16_lossy(&units).trim().to_string()
                    })
            }
            _ => None,
        };
        if let Some(val) = value.filter(|s| !s.is_empty()) {
            match prop_id {
                2 => meta.title = Some(val),
                3 => meta.subject = Some(val),
                4 => meta.author = Some(val),
                _ => {}
            }
        }
    }
}

fn slice_checked(buf: &[u8], offset: u32, len: u32) -> Option<&[u8]> {
    let start = offset as usize;
    let end = start.checked_add(len as usize)?;
    buf.get(start..end)
}

fn read_u16_le(buf: &[u8], offset: usize) -> Option<u16> {
    let slice = buf.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], offset: usize) -> Option<u32> {
    let slice = buf.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}
