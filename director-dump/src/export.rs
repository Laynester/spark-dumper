//! Export module — LibreShockwave-style cast exporter.
//!
//! Produces a per-movie project folder:
//!   <name>/
//!     movie.txt                  ← stage/config (tab-separated, like LibreShockwave)
//!     casts.txt                  ← cast library list
//!     bitmaps/0001_bitmap_<name>.png  + .pal (JASC-PAL) + .regpoint (regX/regY)
//!     sounds/0001_sound_<name>.wav | .aiff | .mp3 | .bin
//!     scripts/0001_script_<name>.ls   ← disassembled Lingo
//!     texts/0001_text_<name>.txt
//!     palettes/0001_palette_<name>.pal
//!     fonts/0001_font_<name>.ttf   (+ NNNN_<fontName>.ttf from XMED/PFR1 links)
//!     fonts.txt                     ← font map manifest (Fmap)
//!     shapes/0001_shape_<name>.bin
//!
//! Cast members are sorted into per-type subfolders, mirroring LibreShockwave's
//! CastExporter layout (cpp/apps/tools/CastExporter.cpp). Filenames use the
//! 1-based cast member NUMBER (CAS* index + DRCF minMember) zero-padded to 4
//! digits, so they match LibreShockwave exports exactly
//! (e.g. `0001_bitmap_pool_tablep_a_0_0_0.png`).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::Path;

use director_rifx::Chunk;
use director_core::{cast, key, clut, bitd, decomp, font, lingo, lscr, stxt, sound};
use director_core::cast::CastListEntry;

/// Export a Director file's contents to a project folder.
pub fn export_project(
    root: &Chunk,
    output_dir: &Path,
    name: &str,
    lasm: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let base = output_dir.join(sanitize_filename(name));
    fs::create_dir_all(&base)?;

    write_movie_txt(root, &base)?;
    write_casts_txt(root, &base, name)?;
    write_linked_casts_txt(root, &base)?;
    let index = FileIndex::new(root);
    export_cast_members(&index, &base, lasm)?;
    export_movie_fonts(&index, &base)?;

    Ok(())
}

type Colors = Vec<(u8, u8, u8)>;

/// Everything about one file that several members need, read once. Looking a
/// chunk up in `root.children` or re-reading the member table per member made
/// the big casts quadratic.
struct FileIndex<'a> {
    root: &'a Chunk,
    by_id: HashMap<u32, &'a Chunk>,
    /// Readable CASt members in chunk order: resource id (or ordinal) + member.
    members: Vec<(u32, cast::CastMember)>,
    /// KEY* links in file order.
    links: Vec<key::KeyEntry>,
    clut_by_id: HashMap<u32, Colors>,
    /// Every CLUT in file order, for the unlinked-palette scorer.
    palettes: Vec<Colors>,
    member_clut: HashMap<u32, u32>,
    /// Cast member number -> CASt resource id (see build_member_number_map).
    member_num_map: HashMap<u32, u32>,
    /// CASt resource ids of the palette members, in cast order.
    palette_member_res: Vec<u32>,
    director_version: u16,
}

impl<'a> FileIndex<'a> {
    fn new(root: &'a Chunk) -> Self {
        let mut by_id = HashMap::new();
        for c in &root.children {
            if let Some(id) = c.source_id {
                by_id.entry(id).or_insert(c);
            }
        }
        let members: Vec<_> = root
            .children_by(b"CASt")
            .iter()
            .enumerate()
            .filter_map(|(i, c)| Some((c.source_id.unwrap_or(i as u32), cast::read_cast_member(c).ok()?)))
            .collect();
        let links: Vec<_> = root
            .children_by(b"KEY*")
            .into_iter()
            .filter_map(|c| key::read_key(c).ok())
            .flat_map(|table| table.entries)
            .collect();
        let mut clut_by_id = HashMap::new();
        let mut palettes = Vec::new();
        for c in root.children_by(b"CLUT") {
            if let Ok(p) = clut::read_clut(c) {
                if let Some(id) = c.source_id {
                    clut_by_id.insert(id, p.colors.clone());
                }
                palettes.push(p.colors);
            }
        }
        let palette_member_res = members
            .iter()
            .filter(|(_, cm)| cm.member_type == cast::CastMemberType::Palette)
            .map(|(id, _)| *id)
            .collect();
        let mut index = FileIndex {
            root,
            by_id,
            members,
            links,
            clut_by_id,
            palettes,
            member_clut: HashMap::new(),
            member_num_map: build_member_number_map(root),
            palette_member_res,
            director_version: director_version_of(root),
        };
        index.member_clut = index.children_tagged(b"CLUT");
        index
    }

    /// Member resource id -> its KEY* child of the given type.
    fn children_tagged(&self, tag: &[u8; 4]) -> HashMap<u32, u32> {
        self.links.iter().filter(|e| &e.child_tag == tag).map(|e| (e.parent_index, e.child_index)).collect()
    }

    fn chunk(&self, id: u32) -> Option<&'a Chunk> {
        self.by_id.get(&id).copied()
    }

    /// The colors a stored clutId names, if this file has them.
    fn palette_for(&self, clut_id: i16) -> Option<&[(u8, u8, u8)]> {
        resolve_exact_colors(
            clut_id,
            &self.member_num_map,
            &self.member_clut,
            &self.clut_by_id,
            &self.palette_member_res,
        )
    }
}

/// Write `dir/name` with as little file system work as possible; on a full
/// export that work outweighs all the decoding.
/// - `dir` is created only when it turns out to be missing.
/// - A file that already holds these bytes is left alone, which makes exporting
///   over an earlier export much cheaper than rewriting it.
fn write_file(dir: &Path, name: &str, data: impl AsRef<[u8]>) -> io::Result<()> {
    let path = dir.join(name);
    let data = data.as_ref();
    let create = || fs::File::create_new(&path)?.write_all(data);
    match create() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(dir)?;
            create()
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if holds(&path, data) { Ok(()) } else { fs::write(&path, data) }
        }
        done => done,
    }
}

/// Whether the file at `path` consists of exactly these bytes.
fn holds(path: &Path, data: &[u8]) -> bool {
    let Ok(file) = fs::File::open(path) else { return false };
    // One spare byte, so that a longer file is noticed.
    let mut found = Vec::with_capacity(data.len() + 1);
    file.take(data.len() as u64 + 1).read_to_end(&mut found).is_ok() && found == data
}

/// The D5+ specific data of a member: the `cast_data_size` bytes after its info
/// block, or what is left of them in a truncated chunk.
fn specific_data(cm: &cast::CastMember) -> &[u8] {
    let start = 12 + cm.cast_info_size as usize;
    let end = (start + cm.cast_data_size as usize).min(cm.raw_data.len());
    cm.raw_data.get(start..end).unwrap_or(&[])
}

/// Effective row pitch for a bitmap (stored pitch, else minimum padded to even).
fn pitch_for(info: &bitd::BitmapInfo) -> usize {
    if info.pitch > 0 {
        info.pitch as usize
    } else {
        let min_pitch = (info.width as usize * info.bits_per_pixel as usize + 7) / 8;
        if min_pitch % 2 == 1 {
            min_pitch + 1
        } else {
            min_pitch
        }
    }
}

/// LibreShockwave closestMacLikePaletteForIndexCounts: score every file CLUT
/// against combined palette-index usage. `covered` counts used indices whose
/// candidate entry is non-black (a black entry means the palette carries no
/// data for that index); ties break on squared-RGB distance to the System Mac
/// palette at the same index. Adopt the winner only when it covers at least
/// half the used pixels. Returns the winning CLUT's index in `palettes` and the
/// covered/total tallies, or None (keep SystemMac).
fn closest_mac_like(
    used_counts: &[i64; 256],
    total: i64,
    palettes: &[Vec<(u8, u8, u8)>],
    mac_colors: &[(u8, u8, u8)],
) -> Option<(usize, i64, i64)> {
    if total == 0 {
        return None;
    }
    let mut best: Option<(usize, i64, i64)> = None;
    let mut best_covered = i64::MIN;
    let mut best_mac_dist = i64::MAX;
    for (ci, colors) in palettes.iter().enumerate() {
        if colors.is_empty() {
            continue;
        }
        let mut covered = 0i64;
        let mut mac_dist = 0i64;
        for (index, &count) in used_counts.iter().enumerate() {
            if count == 0 {
                continue;
            }
            if index >= colors.len() || index >= mac_colors.len() {
                mac_dist += 255 * 255 * 3 * count;
                continue;
            }
            let c = colors[index];
            if c != (0, 0, 0) {
                covered += count;
            }
            let m = mac_colors[index];
            let dr = c.0 as i64 - m.0 as i64;
            let dg = c.1 as i64 - m.1 as i64;
            let db = c.2 as i64 - m.2 as i64;
            mac_dist += (dr * dr + dg * dg + db * db) * count;
        }
        if covered > best_covered || (covered == best_covered && mac_dist < best_mac_dist) {
            best_covered = covered;
            best_mac_dist = mac_dist;
            best = Some((ci, covered, mac_dist));
        }
    }
    if let Some((ci, covered, _)) = best {
        if covered * 2 >= total {
            Some((ci, covered, total))
        } else {
            None
        }
    } else {
        None
    }
}

/// LibreShockwave resolveUnlinkedMacLikePaletteForPaletteId: when a positive
/// clutId fails to resolve to a linked CLUT, aggregate the raw palette-index
/// usage across every bitmap member referencing that clutId (decoded against
/// SystemMac), then pick the single file CLUT best covering the combined usage
/// (one palette for the whole group — the members were authored against one
/// missing palette). Returns clutId -> (palette index in `palettes`, covered,
/// total) when adopted, else clutId -> None (keep SystemMac).
fn resolve_unlinked_defaults(
    index: &FileIndex,
    member_bitd: &HashMap<u32, u32>,
    mac_colors: &[(u8, u8, u8)],
) -> HashMap<i16, Option<(usize, i64, i64)>> {
    let mut counts_by_clut: HashMap<i16, [i64; 256]> = HashMap::new();
    let mut totals_by_clut: HashMap<i16, i64> = HashMap::new();
    // Whether the file itself holds the palette: those ids never reach the
    // scorer, so their (often huge) bitmaps need no decoding here.
    let mut linked: HashMap<i16, bool> = HashMap::new();

    for (member_id, cm) in &index.members {
        if cm.member_type != cast::CastMemberType::Bitmap && cm.member_type != cast::CastMemberType::Picture {
            continue;
        }
        if !(cm.cast_info_size > 0 && cm.cast_data_size > 0 && cm.raw_data.len() >= 12) {
            continue;
        }
        let info = bitd::parse_d7_bitmap_info(specific_data(cm));
        if info.width == 0 || info.height == 0 || info.palette_id <= 0 {
            continue;
        }
        if !matches!(info.bits_per_pixel, 1 | 2 | 4 | 8) {
            continue;
        }
        if *linked.entry(info.palette_id).or_insert_with(|| index.palette_for(info.palette_id).is_some()) {
            continue;
        }
        let Some(bc) = member_bitd.get(member_id).and_then(|id| index.chunk(*id)) else { continue };
        let pitch = pitch_for(&info);
        let Ok(indices) = bitd::decompress_rle(
            bc.data(),
            info.width as usize,
            info.height as usize,
            info.bits_per_pixel,
            pitch,
        ) else {
            continue;
        };
        let counts = counts_by_clut.entry(info.palette_id).or_insert([0i64; 256]);
        for idx in indices {
            counts[idx as usize] += 1;
        }
        *totals_by_clut.entry(info.palette_id).or_insert(0) +=
            (info.width as u32 * info.height as u32) as i64;
    }

    counts_by_clut
        .iter()
        .map(|(id, counts)| (*id, closest_mac_like(counts, totals_by_clut[id], &index.palettes, mac_colors)))
        .collect()
}

/// Resolve a palette through the KEY* chain. The raw CLUT colors are kept
/// verbatim — DirPlayer (+ real Director) render a black CLUT entry as black,
/// and the events window's red palette GENUINELY uses index 249 = black for
/// its border. (LibreShockwave's paletteFromChunk "tail fill" — replacing
/// black entries at 246-254 with SystemMac greys on the theory they're
/// unwritten — is a heuristic this project does NOT follow; it turned the
/// window border grey.)
fn resolve_from_key<'a>(
    res: u32,
    member_clut: &HashMap<u32, u32>,
    clut_by_id: &'a HashMap<u32, Colors>,
) -> Option<&'a [(u8, u8, u8)]> {
    member_clut.get(&res).and_then(|c| clut_by_id.get(c)).map(Vec::as_slice)
}

/// LibreShockwave PaletteResolver::resolveExact(paletteId) for a stored
/// clutId: LS reads `paletteId = storedI16 - 1`, so the stored value maps to
/// member number = stored, and the fallbacks use paletteId (= stored - 1).
/// Order: member number (KEY* CLUT child) -> chunk id == paletteId (KEY* CLUT
/// child) -> CLUT chunk with resource id == paletteId or paletteId+1 ->
/// palette member at index paletteId (its KEY* CLUT child). Colors are raw
/// CLUT values (no tail fill — see resolve_from_key).
fn resolve_exact_colors<'a>(
    clut_id: i16,
    member_num_map: &HashMap<u32, u32>,
    member_clut: &HashMap<u32, u32>,
    clut_by_id: &'a HashMap<u32, Colors>,
    palette_member_res: &[u32],
) -> Option<&'a [(u8, u8, u8)]> {
    if clut_id <= 0 {
        return None;
    }
    let palette_id = clut_id - 1;
    // 1. member number = stored clutId (LS: memberNumber = paletteId + 1).
    if let Some(colors) = member_num_map
        .get(&(clut_id as u32))
        .and_then(|res| resolve_from_key(*res, member_clut, clut_by_id))
    {
        return Some(colors);
    }
    // 1b. Stored-minus-one refs (v31 quirk): some v31 CCTs store the palette
    //     member's number MINUS one on families of bitmaps authored against
    //     the palette at `stored + 1` — every ctlg_dyndeal_* digit/button
    //     stores 32 while the ctlg_dyndeal background — and v14's same-named
    //     members — store the palette member number 33/34 directly, all
    //     rendering the same red deal bubble (verified identical against the
    //     LibreShockwave cast_export2 baseline). The stored member is a real
    //     non-palette member (e.g. a bitmap) with no CLUT child, so the
    //     direct chain fails; accept the next member only when the stored
    //     member itself EXISTS in the member table AND the next one owns a
    //     palette, then fall through unchanged otherwise.
    if member_num_map.contains_key(&(clut_id as u32)) {
        if let Some(colors) = member_num_map
            .get(&(clut_id as u32 + 1))
            .and_then(|res| resolve_from_key(*res, member_clut, clut_by_id))
        {
            return Some(colors);
        }
    }
    // 2. resolveFromChunkId(paletteId): KEY* owner chunk id == paletteId.
    if palette_id > 0 {
        if let Some(colors) = resolve_from_key(palette_id as u32, member_clut, clut_by_id) {
            return Some(colors);
        }
    }
    // 3. CLUT chunk with resource id == paletteId or paletteId+1.
    for id in [palette_id, palette_id + 1] {
        if id > 0 {
            if let Some(colors) = clut_by_id.get(&(id as u32)) {
                return Some(colors);
            }
        }
    }
    // 4. palette member at index paletteId (0-based, cast order).
    if palette_id >= 0 {
        if let Some(res) = palette_member_res.get(palette_id as usize) {
            if let Some(colors) = resolve_from_key(*res, member_clut, clut_by_id) {
                return Some(colors);
            }
        }
    }
    None
}

/// Sanitize a movie folder name (remove extensions, special chars, control bytes).
pub fn sanitize_filename(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() { return "export".to_string(); }
    // Remove .cct, .dcr, .rifx extensions
    let name = name
        .strip_suffix(".cct").unwrap_or(name)
        .strip_suffix(".dcr").unwrap_or(name)
        .strip_suffix(".rifx").unwrap_or(name);
    let mut out = String::new();
    for c in name.chars() {
        if c.is_control() {
            continue; // drop NULs and other control characters
        }
        out.push(match c {
            '/' | '\\' | ':' | ' ' | '.' => '_',
            other => other,
        });
    }
    let out = out.trim_matches('_').to_string();
    let out = if out.len() > 64 { out[..64].to_string() } else { out };
    if out.is_empty() { "member".to_string() } else { out }
}

// ---------------------------------------------------------------------------
// movie.txt / casts.txt
// ---------------------------------------------------------------------------

/// Movie-level config, tab-separated, mirroring LibreShockwave's movie.txt.
///
/// Field offsets follow LibreShockwave ConfigChunk::read (D7 DRCF, big-endian):
///   @0  fileVersion (u16)          @2  fileVersion2 (u16; movie_version)
///   @4  stageTop   @6  stageLeft   @8  stageBottom   @10 stageRight (i16)
///   @12 minMember  @14 maxMember  @16 skip(2)
///   @18 d7StageColorG  @19 d7StageColorB   (D7+; D6: skip 2)
///   @20 commentFont  @22 commentSize  @24 commentStyle
///   @26 isRgb (u8)  @27 stageColorR (u8)
///   @28 bgColor (i16, palette index)
///   @30 skip2  @32 skip4  @36 directorVersion (u16)
///   @38 skip2  @40 skip4  @44 skip4  @48 skip4  @52 skip2
///   @54 tempo (i16)  @56 platform (i16)
///   (trailing, if >= 22 bytes left) skip18  @+18 defaultPaletteCastLib (i16)
///                                            @+20 defaultPaletteMember (i16)
/// stage_width/height = stageRight-stageLeft / stageBottom-stageTop (like LS,
/// which yields 0 for the cast-only Habbo CCTs). Colors: bgColor is a PALETTE
/// index, stageColor packs isRgb<<8|R, stageColorRgb is the resolved RGB
/// (isRgb ? R<<16|G<<8|B : systemMac[stageColorR]). Writes the same 16-field
/// layout LibreShockwave's exportMovieConfig emits (verified against
/// exported-old/habbo/movie.txt).
/// Director version from the DRCF config chunk (u16 @ offset 36), used to gate
/// the 32-bit bitmap channel layout (separated planes for Director >= 1000,
/// interleaved ARGB before — LibreShockwave decode32Bit).
fn director_version_of(root: &Chunk) -> u16 {
    root.child(b"DRCF")
        .and_then(|d| {
            let d = d.data();
            if d.len() >= 38 {
                Some(u16::from_be_bytes([d[36], d[37]]))
            } else {
                None
            }
        })
        .unwrap_or(0)
}

fn write_movie_txt(root: &Chunk, base: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let Some(drcf) = root.child(b"DRCF") else { return Ok(()) };
    let d = drcf.data();
    // CAS*/DRCF payloads are Mac-format big-endian regardless of wrapper.
    let be16 = |o: usize| -> Option<u16> {
        if d.len() >= o + 2 {
            Some(u16::from_be_bytes([d[o], d[o + 1]]))
        } else {
            None
        }
    };
    let bei16 = |o: usize| -> Option<i16> {
        if d.len() >= o + 2 {
            Some(i16::from_be_bytes([d[o], d[o + 1]]))
        } else {
            None
        }
    };
    let beu8 = |o: usize| -> Option<u8> { d.get(o).copied() };

    // 0xRRGGBB hex like LibreShockwave's colorHex (uppercase, 6 digits).
    let color_hex = |v: i32| format!("0x{:06X}", v & 0xFFFFFF);

    // Director version gates the D7 color layout (LibreShockwave: >= 0x208).
    let director_version = be16(36).unwrap_or(0);
    let d7 = director_version >= 0x208;

    let mut out = String::new();
    if let (Some(l), Some(r)) = (bei16(6), bei16(10)) {
        out.push_str(&format!("stage_width\t{}\n", r as i32 - l as i32));
    }
    if let (Some(t), Some(b)) = (bei16(4), bei16(8)) {
        out.push_str(&format!("stage_height\t{}\n", b as i32 - t as i32));
    }
    if let (Some(l), Some(t)) = (bei16(6), bei16(4)) {
        out.push_str(&format!("stage_left\t{l}\n"));
        out.push_str(&format!("stage_top\t{t}\n"));
    }
    if let (Some(r), Some(b)) = (bei16(10), bei16(8)) {
        out.push_str(&format!("stage_right\t{r}\n"));
        out.push_str(&format!("stage_bottom\t{b}\n"));
    }
    // background_color: the DRCF palette-index bg color (LibreShockwave emits
    // the raw index value, e.g. 0x000020 for index 32).
    if let Some(bg) = bei16(28) {
        out.push_str(&format!("background_color\t{}\n", color_hex(bg as i32)));
    }
    // stage_color (isRgb<<8|R) and stage_color_rgb (resolved RGB).
    if d7 {
        if let (Some(g), Some(b)) = (beu8(18), beu8(19)) {
            if let (Some(is_rgb), Some(r)) = (beu8(26), beu8(27)) {
                let stage_color = ((is_rgb as i32) << 8) | r as i32;
                let stage_color_rgb = if is_rgb != 0 {
                    ((r as i32) << 16) | ((g as i32) << 8) | b as i32
                } else {
                    // Non-RGB: stageColorR indexes the system Mac palette
                    // (LibreShockwave ConfigChunk::read resolves it through
                    // systemMacPalette().getColor). fuse_client's stage color
                    // is index 255 = white — keeping the raw index made the
                    // loading-bar/stage backdrop black.
                    let mac = clut::system_mac_palette();
                    let (cr, cg, cb) = mac.colors.get(r as usize % mac.colors.len()).copied().unwrap_or((0, 0, 0));
                    ((cr as i32) << 16) | ((cg as i32) << 8) | cb as i32
                };
                out.push_str(&format!("stage_color\t{}\n", color_hex(stage_color)));
                out.push_str(&format!("stage_color_rgb\t{}\n", color_hex(stage_color_rgb)));
            }
        }
    } else if let Some(sc) = bei16(26) {
        out.push_str(&format!("stage_color\t{}\n", color_hex(sc as i32)));
    }
    if let Some(t) = be16(54) {
        out.push_str(&format!("tempo\t{t}\n"));
    }
    if let Some(min) = be16(12) { out.push_str(&format!("min_member\t{min}\n")); }
    if let Some(max) = be16(14) { out.push_str(&format!("max_member\t{max}\n")); }
    // default_palette castLib:member (trailing DRCF fields, D7).
    if let Some(platform) = bei16(56) {
        let trailing = 58usize;
        if d.len() >= trailing + 22 {
            let cast_lib = i16::from_be_bytes([d[trailing + 18], d[trailing + 19]]);
            let member = i16::from_be_bytes([d[trailing + 20], d[trailing + 21]]);
            out.push_str(&format!("default_palette\t{cast_lib}:{member}\n"));
        }
        out.push_str(&format!("director_version\t{director_version}\n"));
        if let Some(mv) = be16(2) {
            out.push_str(&format!("movie_version\t{mv}\n"));
        }
        out.push_str(&format!("platform\t{platform}\n"));
    }

    fs::write(base.join("movie.txt"), out)?;
    Ok(())
}

/// External casts linked from this movie — one absolute path per line, derived
/// from the MCsL cast list (every entry with a non-empty path; deduped, in
/// list order). Mirrors LibreShockwave's linked_casts.txt (exportLinkedCasts +
/// DirectorFile::getExternalCastPaths). The bundler/runtime read it to know
/// which cast files the movie links (fuse_client, empty.cst, ...) so the
/// CastLoad Manager can fetch and register them — WITHOUT it the linked casts
/// never load and the boot scripts (e.g. fuse_client's global declarations)
/// never run.
fn write_linked_casts_txt(root: &Chunk, base: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let mut paths: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for chunk in root.children_by(b"MCsL") {
        for entry in cast::parse_cast_list(chunk.data()) {
            if entry.path.is_empty() || seen.contains(&entry.path) {
                continue;
            }
            seen.insert(entry.path.clone());
            paths.push(entry.path);
        }
    }
    if paths.is_empty() {
        return Ok(());
    }
    let mut out = String::from("# External casts linked from this movie, one per line.\n");
    for p in &paths {
        out.push_str(p);
        out.push('\n');
    }
    fs::write(base.join("linked_casts.txt"), out)?;
    Ok(())
}

/// Cast library list, mirroring LibreShockwave's casts.txt. The MCsL (Cast
/// List) chunk holds the movie's FULL cast library table — cast 0 (internal)
/// plus every LINKED cast (external .cst/.cct files) and the pre-allocated
/// empty slots, each with its Director-time file path. Previously this only
/// walked the local CAS* member array, so linked casts (fuse_client, the
/// `empty N` placeholders, …) never appeared — exactly the corruption the
/// CastLoad Manager guards against (`the number of castLibs` must match the
/// movie's real list, not just the casts present in this one file).
fn write_casts_txt(root: &Chunk, base: &Path, name: &str) -> Result<(), Box<dyn std::error::Error>> {
    let mut out = String::from(
        "# Cast libraries in this movie. path is empty for internal casts; \
         member_count 0 means an empty cast.\nid\tname\tpath\tmin_member\tmax_member\tmember_count\n",
    );

    let mcsl_chunks = root.children_by(b"MCsL");
    let entries: Vec<CastListEntry> = mcsl_chunks
        .iter()
        .flat_map(|c| cast::parse_cast_list(c.data()))
        .collect();

    if !entries.is_empty() {
        // The movie's own cast list — names, paths, member ranges (LibreShockwave
        // exportCastList format, verified byte-identical against habbo.dcr).
        for e in &entries {
            out.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\t{}\n",
                e.id, e.name, e.path, e.min_member, e.max_member, e.member_count
            ));
        }
        fs::write(base.join("casts.txt"), out)?;
        return Ok(());
    }

    // Fallback (no MCsL — older files): the local CAS* member arrays.
    let cas_chunks = root.children_by(b"CAS*");
    if cas_chunks.is_empty() {
        return Ok(());
    }
    let min_member = root
        .child(b"DRCF")
        .map(|d| {
            let data = d.data();
            if data.len() >= 14 {
                u16::from_be_bytes([data[12], data[13]]) as u32
            } else {
                1
            }
        })
        .unwrap_or(1);

    for (i, cas) in cas_chunks.iter().enumerate() {
        let members = cast::parse_cast_member_list(cas.data());
        let member_count = members.iter().filter(|&&r| r != 0).count();
        let max_member = if members.is_empty() {
            0
        } else {
            min_member + members.len() as u32 - 1
        };
        let cast_name = if i == 0 { name } else { &format!("cast{i}") };
        out.push_str(&format!(
            "{i}\t{cast_name}\t\t{min_member}\t{max_member}\t{member_count}\n"
        ));
    }
    fs::write(base.join("casts.txt"), out)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Cast Member Export
// ---------------------------------------------------------------------------

/// Build the cast member number -> CASt resource id map.
///
/// Director D7 bitmap specificData stores `paletteId` as a cast member
/// NUMBER (not a resource id). The CAS* chunk lists the CASt resource ids in
/// member order; entry i has member number `minMember + i` (minMember from the
/// DRCF config). This map is what lets us resolve a stored paletteId to the
/// palette cast member's CASt resource, whose CLUT child (via KEY*) holds the
/// actual 256-color table. Verified against hh_room_pool: stored 53 -> member
/// 53 -> res 628 (pool_palette) -> CLUT 2572.
fn build_member_number_map(root: &Chunk) -> std::collections::HashMap<u32, u32> {
    // CAS*/DRCF payloads are Mac-format big-endian regardless of whether the
    // file is XFIR- or RIFX-wrapped (verified against hh_room_* CCTs). Do NOT
    // switch these reads to chunk.endian — it would silently break the map.
    let min_member = root
        .child(b"DRCF")
        .map(|d| {
            let data = d.data();
            if data.len() >= 14 {
                u16::from_be_bytes([data[12], data[13]]) as u32
            } else {
                1
            }
        })
        .unwrap_or(1);
    let mut map = std::collections::HashMap::new();
    for cas in root.children_by(b"CAS*") {
        for (i, res) in cast::parse_cast_member_list(cas.data()).into_iter().enumerate() {
            if res != 0 {
                map.insert(min_member + i as u32, res);
            }
        }
    }
    map
}

/// Subfolder a cast member type exports into (LibreShockwave memberFolderName).
fn member_folder(t: cast::CastMemberType) -> &'static str {
    match t {
        cast::CastMemberType::Bitmap | cast::CastMemberType::Picture => "bitmaps",
        cast::CastMemberType::Sound => "sounds",
        cast::CastMemberType::Script => "scripts",
        cast::CastMemberType::Text | cast::CastMemberType::Button => "texts",
        cast::CastMemberType::Palette => "palettes",
        cast::CastMemberType::Font => "fonts",
        cast::CastMemberType::Shape => "shapes",
        cast::CastMemberType::FilmLoop => "filmloops",
        _ => "other",
    }
}

/// Lowercase type name used in filenames (LibreShockwave cast::name).
fn member_type_name(t: cast::CastMemberType) -> &'static str {
    match t {
        cast::CastMemberType::Bitmap | cast::CastMemberType::Picture => "bitmap",
        cast::CastMemberType::Sound => "sound",
        cast::CastMemberType::Script => "script",
        cast::CastMemberType::Text | cast::CastMemberType::Button => "text",
        cast::CastMemberType::Palette => "palette",
        cast::CastMemberType::Font => "font",
        cast::CastMemberType::Shape => "shape",
        cast::CastMemberType::FilmLoop => "filmloop",
        _ => "member",
    }
}

/// LibreShockwave sanitizeFileName: keep alnum + ._- , replace the rest with _.
fn sanitize_member_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    out
}

fn export_cast_members(index: &FileIndex, base: &Path, lasm: bool) -> Result<(), Box<dyn std::error::Error>> {
    let root = index.root;
    let scripts = ScriptIndex::new(index);

    // Fallback palette for members whose clutId doesn't resolve (dead positive
    // references in Habbo CCTs). The Mac system palette is the Director default
    // and empirically renders better than the file's first CLUT.
    let default_palette = clut::system_mac_palette().colors;
    let palette: &[(u8, u8, u8)] = &default_palette;

    // KEY* links each cast member (parent) to its child resources. child_tag is
    // canonical FourCC (key.rs normalizes the stored spelling).
    let member_bitd = index.children_tagged(b"BITD");
    let member_stxt = index.children_tagged(b"STXT");
    let member_xmed = index.children_tagged(b"XMED");
    let member_scvw = index.children_tagged(b"SCVW");
    let member_snd: HashMap<u32, u32> = index
        .links
        .iter()
        .filter(|e| matches!(&e.child_tag, b"SND " | b"snd " | b"ediM"))
        .map(|e| (e.parent_index, e.child_index))
        .collect();

    // The %04d prefix is the REAL Lingo member number (the CAS*-derived
    // number, minMember + CAS* index), NOT the 1-based CASt chunk position.
    // Director addresses members by these numbers — "the next cast member"
    // semantics (ink 9 Mask: the sprite's member + 1, DirPlayer
    // rendering.rs / LibreShockwave SpriteBaker resolveMaskMember) only
    // survive the export when the prefix keeps the original numbering. The
    // chunk-position ordinal can drift far from the member number (empty
    // slots + resource-id ordering), which is exactly how the pool water
    // (vesi2 -> vesimask2) lost its mask adjacency in earlier exports.
    // Verified against the original ccts: pool vesi1=84 -> vesimask1=85,
    // vesi2=89 -> vesimask2=90, terrace dew_vesi1=33 -> dew_vesimask1=34.
    // Inverse: CASt resource id -> real member number (the CAS* map is
    // member number -> resource id). Members with no CAS* entry (unnapped
    // chunks) fall back to the chunk-position ordinal below.
    let member_num_of: HashMap<u32, u32> = index
        .member_num_map
        .iter()
        .map(|(num, res)| (*res, *num))
        .collect();

    // Palette members whose clutId fails the KEY* chain get the LibreShockwave
    // unlinked-mac-like resolution: aggregate index usage across every member
    // with that clutId and pick the file CLUT best covering it.
    let unlinked_defaults = resolve_unlinked_defaults(index, &member_bitd, palette);

    // Text members whose STXT child isn't in KEY* fall back to the STXT chunk
    // at the same ordinal among text members (Habbo CCT pattern), then to the
    // first STXT chunk.
    let stxt_chunks = root.children_by(b"STXT");
    let mut text_member_index = 0usize;

    // Shared CCTs physically contain chunks from OTHER casts (e.g.
    // hh_furni_xx_window_basic.cct holds window_70s_wide text members). Those
    // foreign chunks are not in this cast's CAS* list. The old fallback — the
    // chunk-position ordinal — collided with real CAS*-mapped numbers
    // (window_70s_wide.data and window_basic.props both exported as 0009),
    // and the bundler's one-file-per-member-number dedupe silently dropped
    // one of them (window_basic.props vanished, so solveInk fell back to ink
    // 8 and the window glass lost its matte: white instead of sky). Give
    // foreign chunks numbers past the end of the CAS* range so every member
    // exports and no two share a number.
    let mut used_numbers: HashSet<u32> = member_num_of.values().copied().collect();
    let mut next_free = used_numbers.iter().copied().max().unwrap_or(0) + 1;
    let mut assign_next_free = move || {
        while used_numbers.contains(&next_free) {
            next_free += 1;
        }
        let n = next_free;
        used_numbers.insert(n);
        next_free += 1;
        n
    };

    for (member_id, cm) in &index.members {
        let member_id = *member_id;
        // The export prefix is the real Lingo member number when the CAS*
        // map knows this member; a unique free number for foreign chunks.
        let member_number = member_num_of
            .get(&member_id)
            .copied()
            .unwrap_or_else(|| assign_next_free());

        // Member name comes from the CASt info block (D4+), not Lnam (Lnam is
        // the Lingo script-name table).
        let member_name = if cm.cast_info_size > 0 {
            let info = &cm.raw_data[12..(12 + cm.cast_info_size as usize).min(cm.raw_data.len())];
            cast::read_member_name(info)
        } else {
            None
        }
        // Unnamed members fall back to "member_<chunk source id>" (the CASt
        // source_id, i.e. the member number), matching LibreShockwave's
        // `safeName = "member_" + member->id()` — not the ordinal.
        .unwrap_or_else(|| format!("member_{member_id}"));
        let safe_name = sanitize_member_name(&member_name);
        let safe_name = if safe_name.is_empty() {
            format!("member_{member_id}")
        } else {
            safe_name
        };

        let base_name = format!("{:04}_{}_{}", member_number, member_type_name(cm.member_type), safe_name);
        // Dir is created lazily by each exporter right before its first write,
        // so movies with members that export nothing (no scriptId, no STXT,
        // unknown types) don't get stray empty folders.
        let dir = base.join(member_folder(cm.member_type));

        let result = match cm.member_type {
            cast::CastMemberType::Bitmap | cast::CastMemberType::Picture => export_bitmap(
                cm, index, member_bitd.get(&member_id).copied(), member_num_of.contains_key(&member_id),
                &dir, &base_name, palette, &unlinked_defaults,
            ),
            cast::CastMemberType::Script => export_script(index, &scripts, cm, &dir, &base_name, lasm),
            cast::CastMemberType::Text | cast::CastMemberType::Button => {
                let stxt = member_stxt
                    .get(&member_id)
                    .and_then(|res| index.chunk(*res).filter(|c| c.is(b"STXT")))
                    .or_else(|| stxt_chunks.get(text_member_index).copied());
                let r = export_text(stxt, &dir, &base_name);
                text_member_index += 1;
                r
            }
            cast::CastMemberType::Sound => export_sound(index, member_snd.get(&member_id).copied(), &dir, &base_name),
            cast::CastMemberType::Palette => {
                // The palette member's OWN CLUT child (KEY* parent = this
                // member's CASt resource). This was previously resolved as
                // member number `palette_member_index + 1` (the chunk ordinal
                // among palette members), which is only correct when palette
                // chunk order happens to equal member numbering. In
                // hh_room_floorlobbies the palette chunks run in member order
                // [7, 6, 4, 3, 2, 5, 1, 105, 104], so every palette file was
                // filled from a DIFFERENT member's CLUT (floorlobby_a got
                // floor_lamp's all-black table; the true olive/teal basement
                // table ended up under "topwindows"). Resolve by the member's
                // REAL number so each .pal carries its own table.
                // Raw CLUT values (no tail fill — see resolve_from_key).
                let colors = index
                    .member_num_map
                    .get(&member_number)
                    .and_then(|res| resolve_from_key(*res, &index.member_clut, &index.clut_by_id))
                    .or_else(|| resolve_from_key(member_id, &index.member_clut, &index.clut_by_id));
                export_palette(&dir, &base_name, colors)
            }
            cast::CastMemberType::Font => export_font(index, cm, &dir, &base_name, member_xmed.get(&member_id).copied()),
            cast::CastMemberType::Shape => export_shape(cm, &dir, &base_name),
            cast::CastMemberType::FilmLoop => {
                export_filmloop(index, cm, &dir, &base_name, member_scvw.get(&member_id).copied())
            }
            _ => Ok(()),
        };

        if let Err(e) = result {
            eprintln!("  FAIL {base_name}: {e}");
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Palette resolution report (--palettes)
// ---------------------------------------------------------------------------

/// Print how every bitmap member's palette resolves: built-in system palette,
/// a CLUT linked via KEY*, or the fallback CLUT — plus how the render looks
/// (distinct colors / % black) so palette bugs are visible at a glance.
pub fn report_palettes(root: &Chunk) {
    let index = FileIndex::new(root);
    let director_version = index.director_version;
    // SystemMac is the fallback for unresolvable clutIds (see export_bitmap).
    let builtin_mac_colors = clut::system_mac_palette().colors;

    let member_bitd = index.children_tagged(b"BITD");
    let unlinked_defaults = resolve_unlinked_defaults(&index, &member_bitd, &builtin_mac_colors);

    let mut fallback_count = 0usize;
    let mut fallback_members = Vec::new();
    println!("=== Palette Resolution ===");
    for (member_id, cm) in &index.members {
        let member_id = *member_id;
        if cm.member_type != cast::CastMemberType::Bitmap {
            continue;
        }
        let is_d5 = cm.cast_info_size > 0 && cm.cast_data_size > 0 && cm.raw_data.len() >= 12;
        if !is_d5 {
            continue;
        }
        let info = bitd::parse_d7_bitmap_info(specific_data(cm));
        if info.width == 0 || info.height == 0 {
            continue;
        }

        // Resolve to owned colors first (built-in palettes are heap-allocated),
        // then pick a reference for decoding.
        let builtin = clut::builtin_palette_for_clut_id(info.palette_id);
        let chosen; // assigned in every branch before use
        let mut used_fallback = false;
        // LibreShockwave BitmapInfo::parse reads a stored clutId ONLY when the
        // pitch flag (0x8000) is set (paletteId = stored - 1). No-flag 1-bit
        // mask members leave paletteId at its initializer 0, so they resolve
        // via resolveExact(0) -> palette member index 0, not SystemMac.
        let clut_key = if info.has_palette { info.palette_id } else { 1 };
        let palette_used: Option<&[(u8, u8, u8)]> = if clut_key > 0 {
            // Full LibreShockwave resolveExact chain: member number -> chunk id
            // -> CLUT res id -> palette member index (raw CLUT colors),
            // then the unlinked-mac-like aggregation, then SystemMac.
            if let Some(colors) = index.palette_for(clut_key) {
                chosen = if info.has_palette {
                    format!("resolveExact (paletteId {})", info.palette_id)
                } else {
                    "resolveExact (paletteId 0, 1-bit mask -> palette member index 0)".to_string()
                };
                Some(colors)
            } else if let Some(Some((ci, covered, total))) = unlinked_defaults.get(&clut_key) {
                chosen = format!(
                    "UNLINKED-CLUT[{}] covered {covered}/{total} (paletteId {} unresolvable)",
                    ci, clut_key
                );
                index.palettes.get(*ci).map(|p| p.as_slice())
            } else {
                used_fallback = true;
                chosen = format!("FALLBACK SystemMac (paletteId {} unresolvable)", clut_key);
                Some(&builtin_mac_colors)
            }
        } else {
            match &builtin {
                Some(b) => {
                    chosen = match info.palette_id {
                        0 => "builtin(SystemMac)".to_string(),
                        -2 => "builtin(Grayscale)".to_string(),
                        -101 => "builtin(SystemWinD5)".to_string(),
                        _ => format!("builtin({})", info.palette_id),
                    };
                    Some(b.colors.as_slice())
                }
                None => {
                    used_fallback = true;
                    chosen = format!("FALLBACK SystemMac (clutId {} unhandled)", info.palette_id);
                    Some(&builtin_mac_colors)
                }
            }
        };
        let Some(colors) = palette_used else { continue };
        if used_fallback {
            fallback_count += 1;
            fallback_members.push(member_id);
        }

        // Decode and measure.
        let bitd_chunk = member_bitd
            .get(&member_id)
            .and_then(|id| index.chunk(*id));
        let (black_frac, distinct) = if let Some(bc) = bitd_chunk {
            let pitch = pitch_for(&info);
            match bitd::decode_to_rgba(
                bc.data(),
                info.width as usize,
                info.height as usize,
                info.bits_per_pixel,
                pitch,
                colors,
                if clut_key > 0 && !used_fallback { bitd::IndexScale::Raw } else { bitd::IndexScale::System },
                director_version,
            ) {
                Ok(rgba) => {
                    let mut black = 0u32;
                    let mut set = std::collections::HashSet::new();
                    for px in rgba.chunks_exact(4) {
                        if px[0] < 24 && px[1] < 24 && px[2] < 24 {
                            black += 1;
                        }
                        set.insert(((px[0] >> 4), (px[1] >> 4), (px[2] >> 4)));
                    }
                    let n = (info.width as u32 * info.height as u32).max(1);
                    (black as f32 / n as f32, set.len())
                }
                Err(_) => (1.0, 0),
            }
        } else {
            (0.0, 0)
        };

        let name = cast::read_member_name(
            &cm.raw_data[12..(12 + cm.cast_info_size as usize).min(cm.raw_data.len())],
        )
        .unwrap_or_else(|| format!("member_{member_id}"));
        let flag = if black_frac > 0.6 || distinct <= 1 {
            " <-- SUSPICIOUS"
        } else {
            ""
        };
        println!(
            "  member {member_id:4} ({name:40}) clutId={:4} bpp={} {:.0}x{:.0} | {chosen} | {} colors, {:.0}% black{flag}",
            info.palette_id,
            info.bits_per_pixel,
            info.width,
            info.height,
            distinct,
            black_frac * 100.0,
        );

        // For fallback members, show every CLUT's render so the best fallback
        // is visible in one run.
        // For fallback and unlinked-resolved members, show every CLUT's render
        // so the best fallback is visible in one run.
        if chosen.starts_with("FALLBACK") || chosen.starts_with("UNLINKED-CLUT") {
            if let Some(bc) = bitd_chunk {
                let pitch = pitch_for(&info);
                let mut per_clut = String::new();
                for (ci, colors) in index.palettes.iter().enumerate() {
                    if let Ok(rgba) = bitd::decode_to_rgba(
                        bc.data(),
                        info.width as usize,
                        info.height as usize,
                        info.bits_per_pixel,
                        pitch,
                        colors,
                        bitd::IndexScale::Raw,
                        director_version,
                    ) {
                        let mut black = 0u32;
                        let mut set = std::collections::HashSet::new();
                        for px in rgba.chunks_exact(4) {
                            if px[0] < 24 && px[1] < 24 && px[2] < 24 {
                                black += 1;
                            }
                            set.insert(((px[0] >> 4), (px[1] >> 4), (px[2] >> 4)));
                        }
                        let n = (info.width as u32 * info.height as u32).max(1);
                        per_clut.push_str(&format!(
                            " CLUT[{ci}]={}col/{:.0}%blk",
                            set.len(),
                            black as f32 / n as f32 * 100.0
                        ));
                    }
                }
                // SystemMac for comparison
                let mac = clut::system_mac_palette();
                if let Ok(rgba) = bitd::decode_to_rgba(
                    bc.data(),
                    info.width as usize,
                    info.height as usize,
                    info.bits_per_pixel,
                    pitch,
                    &mac.colors,
                    bitd::IndexScale::System,
                    director_version,
                ) {
                    let mut black = 0u32;
                    let mut set = std::collections::HashSet::new();
                    for px in rgba.chunks_exact(4) {
                        if px[0] < 24 && px[1] < 24 && px[2] < 24 {
                            black += 1;
                        }
                        set.insert(((px[0] >> 4), (px[1] >> 4), (px[2] >> 4)));
                    }
                    let n = (info.width as u32 * info.height as u32).max(1);
                    per_clut.push_str(&format!(
                        " SystemMac={}col/{:.0}%blk",
                        set.len(),
                        black as f32 / n as f32 * 100.0
                    ));
                }
                println!("       alternatives:{per_clut}");
            }
        }
    }
    println!("\n{fallback_count} members fell back to SystemMac: {:?}", fallback_members);
}

// ---------------------------------------------------------------------------
// Bitmap export → PNG (+ .pal + .regpoint sidecars)
// ---------------------------------------------------------------------------

/// Scan CASt/BITD data for D3 child resource entries and find where pixel data starts.
///
/// The D3 format stores 12-byte child resource entries before the actual pixel data.
/// Each entry: u32 le_tag + u32 le_childId + u32 fourCC.
///
/// Uses a two-phase approach:
/// Phase 1: byte-by-byte scan to find the FIRST valid entry (known fourCC + valid
///   tag in 1000-15000, child < 5000).
/// Phase 2: 12-byte stride from first entry, accepting ANY valid tag+child combination
///   regardless of fourCC. This handles entries with unknown fourCC types that
///   appear in Habbo CCTs (e.g. TXTS, ediM). Breaks after 3 consecutive failures
///   to avoid false-positives in RLE-compressed pixel data.
fn find_d3_pixel_data_offset(data: &[u8]) -> Option<usize> {
    let sl = data.len();
    if sl < 16 {
        return None;
    }

    // Known fourCCs for Phase 1 byte-by-byte detection.
    // TXTS (STXT reversed) and ediM (MIDE reversed) appear in Habbo CCT entries.
    let known_fourccs: &[&[u8]] = &[
        b"DTIB", b"muhT", b"TULC", b"FCRD", b"rcsL", b"tXTS", b" DNS",
        b"TXTS", b"ediM", b"fniC", b"*SAC",
    ];

    // Phase 1: find the first valid entry (byte-by-byte scan)
    let mut first_entry_pos = None;
    for p in 0..sl.saturating_sub(11) {
        let candidate = &data[p + 8..p + 12];
        if known_fourccs.contains(&candidate) {
            let tag = u32::from_le_bytes([data[p], data[p+1], data[p+2], data[p+3]]);
            let child_id = u32::from_le_bytes([data[p+4], data[p+5], data[p+6], data[p+7]]);
            if (1000..=15000).contains(&tag) && child_id < 5000 {
                first_entry_pos = Some(p);
                break;
            }
        }
    }

    let first_pos = first_entry_pos?;
    let mut last_valid_end = first_pos + 12;
    let mut consecutive_fails = 0;
    let max_fails = 3;

    // Phase 2: 12-byte stride. Accept ANY valid tag+child regardless of fourCC.
    let mut pos = first_pos + 12;
    while pos + 12 <= sl {
        let tag = u32::from_le_bytes([data[pos], data[pos+1], data[pos+2], data[pos+3]]);
        let child_id = u32::from_le_bytes([data[pos+4], data[pos+5], data[pos+6], data[pos+7]]);

        if (1000..=15000).contains(&tag) && child_id < 5000 {
            last_valid_end = pos + 12;
            consecutive_fails = 0;
        } else {
            consecutive_fails += 1;
            if consecutive_fails >= max_fails {
                break;
            }
        }

        pos += 12;
    }

    Some(last_valid_end)
}

/// JASC-PAL palette text (LibreShockwave paletteExportText).
fn jasc_pal(colors: &[(u8, u8, u8)]) -> String {
    let mut out = String::with_capacity(24 + colors.len() * 12);
    let _ = write!(out, "JASC-PAL\n0100\n{}\n", colors.len());
    for (r, g, b) in colors {
        let _ = writeln!(out, "{r} {g} {b}");
    }
    out
}

fn export_bitmap(
    cm: &cast::CastMember,
    index: &FileIndex,
    bitd_id: Option<u32>,
    listed: bool,
    dir: &Path,
    base_name: &str,
    fallback_palette: &[(u8, u8, u8)],
    unlinked_defaults: &HashMap<i16, Option<(usize, i64, i64)>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let is_d5 = cm.cast_info_size > 0 && cm.cast_data_size > 0 && cm.raw_data.len() >= 12;

    let (width, height, bpp, pitch, pixel_data, info): (usize, usize, u8, usize, &[u8], bitd::BitmapInfo) =
        if is_d5 {
            // D5+ (incl. D7 Habbo CCTs): the trailing `dataLen` bytes of the CASt
            // member hold the bitmap info; the pixels live in the BITD resource
            // linked through KEY*.
            let info = bitd::parse_d7_bitmap_info(specific_data(cm));
            let bitd_chunk = bitd_id.and_then(|id| index.chunk(id));
            let (Some(bitd_chunk), true) = (bitd_chunk, info.width > 0 && info.height > 0) else {
                // No pixels. A member of this cast is still content: movies look
                // it up by name and draw nothing. Foreign chunks are not.
                if listed {
                    write_blank_bitmap(&info, dir, base_name)?;
                }
                return Ok(());
            };
            let w = info.width as usize;
            let h = info.height as usize;
            let bpp = info.bits_per_pixel;
            let pitch = pitch_for(&info);
            (w, h, bpp, pitch, bitd_chunk.data(), info)
        } else {
            // D3 fallback: dimensions from the D3 header, pixels inline after
            // the child resource entries.
            let endian = index.root.endian;
            let (w, h) = match cast::CastMemberType::parse_d3_bitmap_dims(&cm.raw_data, endian) {
                Some((w, h)) => (w as usize, h as usize),
                None => return Ok(()),
            };
            let bpp = 8u8;
            let pitch = (w * bpp as usize + 7) / 8;
            let pitch = if pitch % 2 == 1 { pitch + 1 } else { pitch };
            let data = match find_d3_pixel_data_offset(&cm.raw_data) {
                Some(offset) if cm.raw_data.len() - offset > 50 => &cm.raw_data[offset..],
                _ => &cm.raw_data[..],
            };
            (w, h, bpp, pitch, data, bitd::BitmapInfo::default())
        };

    if width == 0 || height == 0 || bpp == 0 {
        return Ok(());
    }

    // Resolve this member's palette. The stored paletteId is a cast member
    // NUMBER (not a resource id): number -> CASt resource (CAS*) -> that
    // palette member's CLUT child (KEY* -> CLUT resource) -> 256 colors.
    //   clutId <= 0 → built-in system palette (stored id - 1:
    //                 0→SystemMac, -2→Grayscale, -101→SystemWinD5, ...)
    let builtin;
    // LibreShockwave BitmapInfo::parse reads a stored clutId ONLY when the
    // pitch flag (0x8000) is set (paletteId = stored - 1). No-flag 1-bit
    // mask members leave paletteId at its initializer 0, so they resolve via
    // resolveExact(0) -> palette member index 0, not SystemMac. Only applies
    // to D5+ members; D3 fallback members keep builtin(SystemMac).
    let clut_key = if is_d5 && !info.has_palette {
        1
    } else {
        info.palette_id
    };
    // Palette members are indexed raw; only the built-in tables spread 2/4-bit
    // values (see IndexScale).
    let mut scale = bitd::IndexScale::Raw;
    let member_palette: &[(u8, u8, u8)] = if clut_key > 0 {
        // Full LibreShockwave resolveExact chain: member number -> chunk id ->
        // CLUT res id -> palette member index (raw CLUT colors),
        // then the unlinked-mac-like aggregation, then SystemMac.
        if let Some(colors) = index.palette_for(clut_key) {
            colors
        } else if let Some(colors) = unlinked_defaults
            .get(&clut_key)
            .and_then(|opt| *opt)
            .and_then(|(ci, _, _)| index.palettes.get(ci))
        {
            colors.as_slice()
        } else {
            scale = bitd::IndexScale::System;
            fallback_palette
        }
    } else {
        scale = bitd::IndexScale::System;
        builtin = clut::builtin_palette_for_clut_id(info.palette_id);
        builtin
            .as_ref()
            .map(|p: &clut::Palette| p.colors.as_slice())
            .unwrap_or(fallback_palette)
    };
    let mut png = Vec::new();
    // 8-bit palette bitmaps are written as INDEXED PNGs (color type 3, PLTE =
    // the member's palette) so the pixel INDICES survive the export. The
    // runtime's `member.paletteRef = member(<pattern palette>)` remap (room
    // wall/floor patterns: Private Room Engine setWallPaper/setFloorPattern)
    // recolors each pixel by its index through the target palette — an RGBA
    // export loses that mapping when several indices share one color (the
    // fuzzy floor tile's dither interior is all-white in its own palette but
    // a white/gray checkerboard through floor_fuzzy1). Indexed is also
    // smaller (1 byte/px vs 4). All other bit depths keep the RGBA export.
    if bpp == 8 && !member_palette.is_empty() {
        let indices = bitd::decompress_rle(pixel_data, width, height, bpp, pitch)
            .map_err(|e| format!("decode: {e}"))?;
        let pal: Vec<u8> = member_palette
            .iter()
            .take(256)
            .flat_map(|(r, g, b)| [*r, *g, *b])
            .collect();
        let mut enc = png::Encoder::new(&mut png, width as u32, height as u32);
        enc.set_color(png::ColorType::Indexed);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_palette(pal);
        let mut writer = enc.write_header()?;
        writer.write_image_data(&indices)?;
    } else {
        let mut rgba = bitd::decode_to_rgba(
            pixel_data,
            width,
            height,
            bpp,
            pitch,
            member_palette,
            scale,
            index.director_version,
        )
        .map_err(|e| format!("decode: {e}"))?;
        // 32-bit bitmaps whose updateFlags clear useAlpha have NO usable alpha
        // channel — DirPlayer renders them as opaque RGB and keys the background
        // at RENDER time on the pixel-0,0 color (drawing.rs `32 && !use_alpha` →
        // matte). The exporter must NOT matte/key; it exports the pure image, and
        // the runtime does the keying. hh_patch_uk pelle_kyltti1's alpha plane
        // covers only a stray corner diamond while its RGB planes hold the full
        // sign — exporting the alpha channel made the sign vanish into a sliver.
        // Export the RGB planes fully opaque; the runtime's ink-8 matte (pixel-
        // (0,0) flood) then keys the background like DirPlayer.
        if bpp == 32 && !info.use_alpha {
            for px in rgba.chunks_mut(4) {
                px[3] = 255;
            }
        }
        let Some(img) = image::RgbaImage::from_raw(width as u32, height as u32, rgba) else {
            return Err("Failed to create RgbaImage from raw pixels".into());
        };
        img.write_to(&mut io::Cursor::new(&mut png), image::ImageFormat::Png)?;
    }
    write_file(dir, &format!("{base_name}.png"), png)?;

    // .pal sidecar (JASC-PAL) — skipped for 32bpp+ (no palette; LibreShockwave
    // exportBitmapPalette rule).
    if bpp < 32 && !member_palette.is_empty() {
        write_file(dir, &format!("{base_name}.pal"), jasc_pal(member_palette))?;
    }
    write_regpoint(&info, dir, base_name)
}

fn write_regpoint(info: &bitd::BitmapInfo, dir: &Path, base_name: &str) -> Result<(), Box<dyn std::error::Error>> {
    let reg = format!("regX={}\nregY={}\n", info.reg_x, info.reg_y);
    write_file(dir, &format!("{base_name}.regpoint"), reg)?;
    Ok(())
}

/// A bitmap member that holds no pixels, written fully transparent. PNG has no
/// 0x0 image, so an empty member becomes a single clear pixel.
fn write_blank_bitmap(info: &bitd::BitmapInfo, dir: &Path, base_name: &str) -> Result<(), Box<dyn std::error::Error>> {
    let mut png = Vec::new();
    image::RgbaImage::new(info.width.max(1) as u32, info.height.max(1) as u32)
        .write_to(&mut io::Cursor::new(&mut png), image::ImageFormat::Png)?;
    write_file(dir, &format!("{base_name}.png"), png)?;
    write_regpoint(info, dir, base_name)
}

// ---------------------------------------------------------------------------
// Script export → decompiled Lingo source (.ls, LibreShockwave header style)
// ---------------------------------------------------------------------------

/// The file's script tables, read once for all script members.
struct ScriptIndex {
    /// None when the file has no script context; Err when it is unreadable.
    context: Option<Result<lscr::ScriptContext, String>>,
    /// Lnam name table named by the context, for handler identifiers.
    names: Option<lscr::ScriptNames>,
    /// Lscr resource -> type of the script member that owns it through KEY*.
    type_by_lscr: HashMap<u32, lscr::ScriptType>,
    /// scriptId -> type of the first script member that stores it.
    type_by_script_id: HashMap<i32, lscr::ScriptType>,
}

impl ScriptIndex {
    fn new(index: &FileIndex) -> Self {
        let context = index
            .root
            .child(b"LctX")
            .or_else(|| index.root.child(b"Lctx"))
            .map(|c| lscr::read_script_context(c).map_err(|e| e.to_string()));
        let names = match &context {
            Some(Ok(ctx)) if ctx.lnam_section_id > 0 => index
                .chunk(ctx.lnam_section_id as u32)
                .filter(|c| c.is(b"Lnam"))
                .and_then(|c| lscr::read_script_names(c).ok()),
            _ => None,
        };
        let mut type_by_member = HashMap::new();
        let mut type_by_script_id = HashMap::new();
        for (id, cm) in &index.members {
            let Some(script_type) = script_member_type(cm) else { continue };
            type_by_member.entry(*id).or_insert(script_type);
            let info = &cm.raw_data[12..(12 + cm.cast_info_size as usize).min(cm.raw_data.len())];
            if let Some(script_id) = cast::read_member_script_id(info) {
                type_by_script_id.entry(script_id).or_insert(script_type);
            }
        }
        let mut type_by_lscr = HashMap::new();
        for link in &index.links {
            if let Some(script_type) = type_by_member.get(&link.parent_index) {
                type_by_lscr.entry(link.child_index).or_insert(*script_type);
            }
        }
        ScriptIndex { context, names, type_by_lscr, type_by_script_id }
    }
}

fn export_script(
    index: &FileIndex,
    scripts: &ScriptIndex,
    cm: &cast::CastMember,
    dir: &Path,
    base_name: &str,
    lasm: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    // A script member's info block stores a `scriptId` — a 1-based index into
    // the LctX ScriptContext entries. That entry's `sectionId` is the LSCR
    // resource id holding the bytecode; the LctX also names the Lnam resource
    // whose name table resolves handler name ids to identifiers.
    // (Verified against hh_room_park/fuse_client: member 652 park_a -> scriptId
    // 4 -> LctX entry[3] -> Lscr 770; fuse Object API -> 4 -> Lscr 142.)
    let info = if cm.cast_info_size > 0 {
        &cm.raw_data[12..(12 + cm.cast_info_size as usize).min(cm.raw_data.len())]
    } else {
        &cm.raw_data[12..]
    };
    let Some(script_id) = cast::read_member_script_id(info) else {
        return Ok(()); // no scriptId → script lives in another cast
    };

    let ctx = match &scripts.context {
        Some(Ok(ctx)) => ctx,
        Some(Err(e)) => return Err(e.clone().into()),
        None => return Ok(()),
    };
    let Some(lscr_res) = ctx.script_resource(script_id) else {
        return Ok(()); // scriptId not in LctX → shared/foreign script
    };
    let Some(lscr_chunk) = index.chunk(lscr_res).filter(|c| c.is(b"Lscr")) else {
        return Err(format!("Lscr resource {lscr_res} not found in file").into());
    };

    let script = lscr::read_script(lscr_chunk, true)?;

    // Director file version (DRCF directorVersion @36). LibreShockwave's
    // DirectorFile::version() = config_->directorVersion(), which drives the
    // decompiler's dot-syntax switch (>= 700) and variable multiplier.
    let version = index.director_version as i32;

    // `-- Type:` header uses the RESOLVED script type, replicating
    // LibreShockwave ScriptChunk::resolvedScriptType -> DirectorFile::
    // getScriptType: first the KEY* owner cast member of the Lscr chunk, then
    // the LctX scriptId owner member, else the Lscr's own type.
    let resolved_type = scripts
        .type_by_lscr
        .get(&lscr_res)
        .or_else(|| scripts.type_by_script_id.get(&script_id))
        .copied()
        .unwrap_or(script.script_type);

    let text = decomp::decompile_script(&script, scripts.names.as_ref(), version, true);

    // LibreShockwave exportScript header (CastExporter.cpp):
    // `-- Cast member: <name>` + `-- Type: <display name>` + blank line.
    let member_name = cast::read_member_name(info).unwrap_or_default();
    let header = format!(
        "-- Cast member: {member_name}\n-- Type: {}\n\n",
        resolved_type.display_name()
    );
    write_file(dir, &format!("{base_name}.ls"), format!("{header}{text}"))?;

    // --lasm: also write the raw bytecode disassembly (opcode-level) so the
    // decompiled .ls can be verified against the real LSCR instructions.
    if lasm {
        let dasm = lingo::disassemble_script(&script, scripts.names.as_ref());
        write_file(dir, &format!("{base_name}.lasm"), lingo::format_script(&dasm),
        )?;
    }
    Ok(())
}

/// A D5+ script member's type code (specificData[0..2], u16 BE —
/// CastMemberChunk::getScriptType).
fn script_member_type(cm: &cast::CastMember) -> Option<lscr::ScriptType> {
    if cm.member_type != cast::CastMemberType::Script || cm.cast_info_size == 0 {
        return None;
    }
    let code = specific_data(cm).get(..2)?;
    Some(lscr::ScriptType::from_code(u16::from_be_bytes([code[0], code[1]]) as i32))
}

// ---------------------------------------------------------------------------
// Sound export → WAV (SND) or aiff/mp3/bin (ediM)
// ---------------------------------------------------------------------------

fn export_sound(
    index: &FileIndex,
    snd_id: Option<u32>,
    dir: &Path,
    base_name: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    // Prefer the SND/ediM chunk linked through KEY*.
    if let Some(res) = snd_id {
        if let Some(chunk) = index.chunk(res) {
            if write_sound_chunk(chunk, dir, base_name).is_ok() {
                return Ok(());
            }
        }
    }
    // Fallback: scan all sound chunks (unlinked members).
    for tag in [b"SND ", b"snd ", b"sndH", b"sndS", b"ediM"].iter() {
        for chunk in index.root.children_by(tag) {
            if write_sound_chunk(chunk, dir, base_name).is_ok() {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn write_sound_chunk(chunk: &Chunk, dir: &Path, base_name: &str) -> Result<(), Box<dyn std::error::Error>> {
    let data = chunk.data();
    // Container sniff FIRST — it applies to every sound tag, not just ediM.
    // The Habbo corpus ships its sound members inside a Sulake custom
    // container (format fields + a "© 2007 Sulake Corp" block + an offset
    // table) followed by the REAL MP3 frames, and that container can arrive
    // under 'SND ' just as often as 'ediM'. The old SND path misread the
    // container as Mac 'snd ' data (its first u16s parsed as "extended format"
    // with a bogus 98385 Hz sample rate) and dumped the WHOLE container as
    // 8-bit PCM — which plays back as static. Detect the wrapper by scanning
    // for the first valid MPEG frame sync and strip it (plus any trailing
    // 0xFF padding) so the runtime gets a standard MP3, byte-identical to the
    // libreshockwave export.
    if data.starts_with(b"FORM") {
        write_file(dir, &format!("{base_name}.aiff"), data)?;
        return Ok(());
    }
    if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WAVE" {
        write_file(dir, &format!("{base_name}.wav"), data)?;
        return Ok(());
    }
    if data.starts_with(b"ID3") || (data.len() > 2 && data[0] == 0xFF && (data[1] & 0xE0) == 0xE0) {
        write_file(dir, &format!("{base_name}.mp3"), data)?;
        return Ok(());
    }
    if let Some(sync) = find_mp3_sync(data) {
        // Sulake-wrapped MP3: the bytes from the first frame sync are the real
        // MP3. Trim the trailing 0xFF padding run like the reference export.
        let mut end = data.len();
        while end > sync + 4 && data[end - 1] == 0xFF {
            end -= 1;
        }
        write_file(dir, &format!("{base_name}.mp3"), &data[sync..end])?;
        return Ok(());
    }
    if chunk.is(b"ediM") {
        // Embedded media that isn't a recognizable container: keep the raw
        // bytes under .bin so no member is lost (the bundler ranks it lowest).
        write_file(dir, &format!("{base_name}.bin"), data)?;
        return Ok(());
    }
    // Real Mac 'snd ' resource (the sniffs above only fall through for actual
    // PCM sound data) — decode the header and write a proper WAV.
    match sound::read_snd(chunk) {
        Ok(sd) => {
            let sample_rate = if sd.info.sample_rate > 0 { sd.info.sample_rate } else { 22050 };
            let sample_size = if sd.info.sample_size > 0 { sd.info.sample_size } else { 8 };
            let channels = if sd.info.channels > 0 { sd.info.channels } else { 1 };
            let wav = make_wav(&sd.raw_data, sample_rate, sample_size, channels);
            write_file(dir, &format!("{base_name}.wav"), &wav)?;
            Ok(())
        }
        Err(_) => Err("SND parse failed".into()),
    }
}

/// First valid MPEG audio frame sync (0xFF Ex with a well-formed header), or
/// None. Validates the version/layer/bitrate/sample-rate fields so 0xFF
/// padding runs inside container headers are skipped (0xFF FF FF parses as a
/// free-format bitrate index and is rejected).
fn find_mp3_sync(data: &[u8]) -> Option<usize> {
    for i in 0..data.len().saturating_sub(4) {
        if data[i] != 0xFF || (data[i + 1] & 0xE0) != 0xE0 {
            continue;
        }
        let version = (data[i + 1] >> 3) & 0x3;
        let layer_bits = (data[i + 1] >> 1) & 0x3;
        let bitrate_idx = (data[i + 2] >> 4) & 0xF;
        let sr_idx = (data[i + 2] >> 2) & 0x3;
        if version == 1 || layer_bits == 0 || sr_idx == 3 || bitrate_idx == 0 || bitrate_idx == 15 {
            continue;
        }
        return Some(i);
    }
    None
}

/// Build a WAV file from raw PCM data.
fn make_wav(pcm_data: &[u8], sample_rate: u32, sample_size: u8, channels: u8) -> Vec<u8> {
    let bytes_per_sample = (sample_size as u32) / 8;
    let block_align = bytes_per_sample * channels as u32;
    let byte_rate = sample_rate * block_align;
    let data_size = pcm_data.len() as u32;
    let file_size = 36 + data_size;

    let mut wav = Vec::with_capacity(file_size as usize);

    // RIFF header
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&file_size.to_le_bytes());
    wav.extend_from_slice(b"WAVE");

    // fmt chunk
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // chunk size
    wav.extend_from_slice(&1u16.to_le_bytes());  // PCM format
    wav.extend_from_slice(&(channels as u16).to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&(block_align as u16).to_le_bytes());
    wav.extend_from_slice(&(sample_size as u16).to_le_bytes());

    // data chunk
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_size.to_le_bytes());
    wav.extend_from_slice(pcm_data);

    wav
}

// ---------------------------------------------------------------------------
// Text export → .txt
// ---------------------------------------------------------------------------

fn export_text(
    stxt_chunk: Option<&Chunk>,
    dir: &Path,
    base_name: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(chunk) = stxt_chunk else { return Ok(()) };
    if let Ok(s) = stxt::read_stxt(chunk) {
        // LibreShockwave normalizeText: \r -> \n, collapsing \r\n to one \n.
        let text = s.text.replace("\r\n", "\n").replace('\r', "\n");
        write_file(dir, &format!("{base_name}.txt"), text)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Palette export → .pal
// ---------------------------------------------------------------------------

fn export_palette(
    dir: &Path,
    base_name: &str,
    colors: Option<&[(u8, u8, u8)]>,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(colors) = colors {
        write_file(dir, &format!("{base_name}.pal"), jasc_pal(colors))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Font export → .ttf (XMED/PFR1 payloads) + movie-wide font pass + fonts.txt
// ---------------------------------------------------------------------------

/// Find the XMED chunk referenced by a KEY* link and, if it carries a PFR1
/// payload, parse it and convert it to TTF bytes plus the font's internal name.
fn try_font_ttf(index: &FileIndex, res: u32) -> Option<(Vec<u8>, String)> {
    let chunk = index.chunk(res)?;
    let data = chunk.data();
    if data.len() < 4 || &data[..4] != b"PFR1" {
        return None;
    }
    let font = font::parse_fr1(data)?;
    Some((font::convert_ttf(&font, &font.font_name), font.font_name))
}

/// Export a Font cast member's linked XMED chunk as `.ttf`, falling back to
/// the raw `.bin` when no PFR1 payload is available (LibreShockwave's
/// exportFont, with the raw .bin preserved as our previous behavior).
fn export_font(
    index: &FileIndex,
    cm: &cast::CastMember,
    dir: &Path,
    base_name: &str,
    xmed_id: Option<u32>,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(res) = xmed_id {
        if let Some((ttf, _)) = try_font_ttf(index, res) {
            write_file(dir, &format!("{base_name}.ttf"), ttf)?;
            return Ok(());
        }
    }
    export_raw(cm, dir, base_name)
}

/// Movie-wide font pass (LibreShockwave exportMovieFonts): every member's
/// linked XMED chunk that carries a PFR1 payload is exported as
/// `fonts/NNNN_<fontName>.ttf`, numbered by export order and deduped by chunk
/// id. Also writes `fonts.txt` from Fmap chunks when present.
///
/// Verified against LibreShockwave's exported hh_interface: both .ttf files
/// and fonts.txt are byte-identical.
fn export_movie_fonts(index: &FileIndex, base: &Path) -> Result<(), Box<dyn std::error::Error>> {
    // KEY* XMED links: member id -> linked media chunk id.
    let member_xmed = index.children_tagged(b"XMED");

    let mut exported: HashSet<u32> = HashSet::new();
    let mut font_ordinal = 0u32;
    for (member_id, cm) in &index.members {
        if cm.member_type == cast::CastMemberType::Font {
            // Font members are handled by export_font in the member pass.
            continue;
        }
        let Some(res) = member_xmed.get(member_id) else { continue };
        // Dedupe by the linked chunk id (KEY* child index == LS chunk id).
        if !exported.insert(*res) {
            continue;
        }
        let Some((ttf, font_name)) = try_font_ttf(index, *res) else { continue };
        let safe_name = sanitize_member_name(&font_name);
        let safe_name = if safe_name.is_empty() {
            format!("font_{res}")
        } else {
            safe_name
        };
        font_ordinal += 1;
        let name = format!("{font_ordinal:04}_{safe_name}.ttf");
        if let Err(e) = write_file(&base.join("fonts"), &name, ttf) {
            // Keep exporting the remaining fonts (LibreShockwave catches per-font).
            eprintln!("  FAIL fonts/{name}: {e}");
        }
    }

    // fonts.txt manifest from Fmap chunks.
    let mut manifest = String::new();
    for fmap in index.root.children_by(b"Fmap") {
        for entry in font::parse_fmap(fmap.data()) {
            manifest.push_str(&format!("{}\t{}\t{}\n", entry.font_id, entry.platform, entry.font_name));
        }
    }
    if !manifest.is_empty() {
        fs::write(base.join("fonts.txt"), manifest)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Shape export (shapes) → .txt
// ---------------------------------------------------------------------------

/// Shape members export as `shapes/NNNN_shape_<name>.txt` (key: value lines)
/// — the format the runtime's parseShapeText consumes to draw the entry/room
/// scenes' solid-fill rects/ovals. The data block sits after the CASt header
/// (u32 type, u32 infoLen, u32 dataLen) and the info section.
fn export_shape(cm: &cast::CastMember, dir: &Path, base_name: &str) -> Result<(), Box<dyn std::error::Error>> {
    let is_d5 = cm.cast_info_size > 0 && cm.cast_data_size > 0 && cm.raw_data.len() >= 12;
    let block: &[u8] = if is_d5 {
        let start = 12 + cm.cast_info_size as usize;
        let len = cm.cast_data_size as usize;
        if start + len <= cm.raw_data.len() {
            &cm.raw_data[start..start + len]
        } else if start <= cm.raw_data.len() {
            &cm.raw_data[start..]
        } else {
            &[]
        }
    } else {
        &cm.raw_data
    };
    let Some(info) = cast::ShapeInfo::parse(block) else {
        // Not parseable as a shape — fall back to raw .bin so nothing is lost.
        write_file(dir, &format!("{base_name}.bin"), &cm.raw_data)?;
        return Ok(());
    };
    write_file(dir, &format!("{base_name}.txt"), info.to_text())?;
    Ok(())
}

// Film loop export (filmloops) → .txt
// ---------------------------------------------------------------------------

/// One sprite record of a film-loop frame: a cast member drawn at a position
/// on the loop's mini-stage (the SCVW score), scaled to the record's display
/// size, with the record's own ink/blend.
struct FilmLoopSprite {
    member: u16,
    x: i16,
    y: i16,
    w: u16,
    h: u16,
    ink: u8,
    blend: u8,
}

/// Film loops export as `filmloops/NNNN_filmloop_<name>.txt` with the loop's
/// display size (the CASt initialRect) and the full per-frame sprite
/// composition from the member's SCVW child — a mini-score whose sprite
/// records carry the frame cast member ids, positions, display sizes and inks
/// (e.g. hh_room_gold member 19 "waterloop": 48 frames of 8 matte tiles
/// scrolling across the pool). The `frames:` line is the deduped member
/// sequence for simple playback; the `frame N:` blocks are what the renderer
/// composes.
fn export_filmloop(
    index: &FileIndex,
    cm: &cast::CastMember,
    dir: &Path,
    base_name: &str,
    scvw_res: Option<u32>,
) -> Result<(), Box<dyn std::error::Error>> {
    // D5+ cast data: [u32 type][u32 infoSize][u32 dataSize][info][data]. The
    // film loop's data block starts with its initialRect (u16 top, left,
    // bottom, right — big-endian, like the rest of the member data).
    let mut width = 0u16;
    let mut height = 0u16;
    let mut origin_x = 0u16;
    let mut origin_y = 0u16;
    if cm.cast_info_size > 0 && cm.cast_data_size > 0 && cm.raw_data.len() >= 12 {
        let start = 12 + cm.cast_info_size as usize;
        let len = cm.cast_data_size as usize;
        let block = if start + len <= cm.raw_data.len() {
            &cm.raw_data[start..start + len]
        } else {
            &[]
        };
        if block.len() >= 8 {
            let top = u16::from_be_bytes([block[0], block[1]]);
            let left = u16::from_be_bytes([block[2], block[3]]);
            let bottom = u16::from_be_bytes([block[4], block[5]]);
            let right = u16::from_be_bytes([block[6], block[7]]);
            origin_x = left;
            origin_y = top;
            width = right.saturating_sub(left);
            height = bottom.saturating_sub(top);
        }
    }

    let mut frame_sprites: Vec<Vec<FilmLoopSprite>> = Vec::new();
    if let Some(res) = scvw_res {
        if let Some(scvw) = index.chunk(res).filter(|c| c.is(b"SCVW")) {
            frame_sprites = parse_scvw_frames(scvw.data());
        }
    }

    // Deduped member sequence (first member of each frame, consecutive repeats
    // collapsed) for simple frame-list consumers.
    let mut frames: Vec<u16> = Vec::new();
    for sprites in &frame_sprites {
        if let Some(first) = sprites.first() {
            if frames.last() != Some(&first.member) {
                frames.push(first.member);
            }
        }
    }

    let mut out = String::new();
    out.push_str(&format!("width: {width}\nheight: {height}\n"));
    out.push_str(&format!("originX: {origin_x}\noriginY: {origin_y}\n"));
    out.push_str(&format!("frames: {}\n", frame_sprites.len()));
    if !frames.is_empty() {
        out.push_str("members:");
        for f in &frames {
            out.push_str(&format!(" {f}"));
        }
        out.push('\n');
    }
    for (i, sprites) in frame_sprites.iter().enumerate() {
        if sprites.is_empty() {
            continue;
        }
        out.push_str(&format!("frame {}:\n", i + 1));
        for s in sprites {
            out.push_str(&format!(
                "  sprite: member={} x={} y={} w={} h={} ink={} blend={}\n",
                s.member, s.x, s.y, s.w, s.h, s.ink, s.blend
            ));
        }
    }
    write_file(dir, &format!("{base_name}.txt"), out)?;
    Ok(())
}

/// Parse a D6+ SCVW mini-score into per-frame sprite records.
///
/// Layout (ScummVM Score::loadFrames / Frame::readChannelD7): the SCVW starts
/// with the sprite-detail index (u32 listStart at offset 8), the frame header
/// lives at the first detail offset, and frames follow as [u16 size][(u16 chSize,
/// u16 chOffset, chSize bytes)...]. Channel data is a run of consecutive
/// 48-byte sprite-channel slots starting at absolute offset 288; each slot's
/// fields sit at slot-relative offsets (0 spriteType, 1 ink&0x3f, 6 member,
/// 12 y, 14 x, 16 h, 18 w, 21 blend). We keep the cast-member sprites
/// (spriteType 0x10) that carry a real member id.
fn parse_scvw_frames(data: &[u8]) -> Vec<Vec<FilmLoopSprite>> {
    let read_u16 = |p: usize| u16::from_be_bytes([data[p], data[p + 1]]);
    let read_u32 = |p: usize| u32::from_be_bytes([data[p], data[p + 1], data[p + 2], data[p + 3]]);

    if data.len() < 12 {
        return Vec::new();
    }
    let list_start = read_u32(8) as usize;
    let index_start = list_start + 12;
    if data.len() < index_start + 8 {
        return Vec::new();
    }
    let list_size = read_u32(list_start + 4) as usize;
    let frame_data_offset = index_start + list_size * 4;
    let first_off = read_u32(index_start) as usize;
    let hp = frame_data_offset + first_off;
    if data.len() < hp + 20 {
        return Vec::new();
    }
    let num_of_frames = read_u32(hp + 8);
    let num_channels = read_u16(hp + 16);
    let first_frame_pos = hp + 20; // both version branches consume one trailing u16

    const MAIN: usize = 288; // kMainChannelSizeD7
    const SPR: usize = 48;   // kSprChannelSizeD7

    let mut frames: Vec<Vec<FilmLoopSprite>> = Vec::new();
    let mut p = first_frame_pos;
    for _ in 0..num_of_frames {
        if p + 2 > data.len() {
            break;
        }
        let mut frame_size = read_u16(p) as usize;
        if frame_size == 0 {
            break;
        }
        frame_size -= 2;
        p += 2;
        let frame_end = p + frame_size;
        let mut sprites: Vec<FilmLoopSprite> = Vec::new();
        while p + 4 <= frame_end && p + 4 <= data.len() {
            let ch_size = read_u16(p) as usize;
            let ch_off = read_u16(p + 2) as usize;
            p += 4;
            let data_start = p;
            p = (p + ch_size).min(frame_end);

            let mut slot = 0usize;
            while slot * SPR < ch_size {
                let slot_abs = ch_off + slot * SPR;
                if slot_abs >= MAIN && slot_abs < MAIN + num_channels as usize * SPR {
                    let di = slot * SPR;
                    let field = |i: usize| -> Option<u8> {
                        if i < ch_size && data_start + di + i < data.len() {
                            Some(data[data_start + di + i])
                        } else {
                            None
                        }
                    };
                    let be16 = |i: usize| -> Option<u16> {
                        Some(((field(i)? as u16) << 8) | field(i + 1)? as u16)
                    };
                    let be16s = |i: usize| -> Option<i16> { be16(i).map(|v| v as i16) };
                    let sprite_type = field(0);
                    let member = be16(6);
                    if sprite_type == Some(0x10) {
                        if let (Some(m), Some(x), Some(y), Some(w), Some(h)) =
                            (member, be16s(14), be16s(12), be16(18), be16(16))
                        {
                            if m > 0 && m < 10000 && w > 0 && h > 0 {
                                sprites.push(FilmLoopSprite {
                                    member: m,
                                    x,
                                    y,
                                    w,
                                    h,
                                    ink: field(1).map(|v| v & 0x3f).unwrap_or(0),
                                    blend: field(21).unwrap_or(0),
                                });
                            }
                        }
                    }
                }
                slot += 1;
            }
        }
        frames.push(sprites);
        p = frame_end;
    }
    frames
}

/// Raw member data (fonts fall back here only when no linked PFR1 XMED payload
/// exists). The .bin is the member's full CASt data (D5 header + info block).
fn export_raw(cm: &cast::CastMember, dir: &Path, base_name: &str) -> Result<(), Box<dyn std::error::Error>> {
    write_file(dir, &format!("{base_name}.bin"), &cm.raw_data)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use director_rifx::chunk::read_chunk;

    /// The real Sulake container header from hh_purse's naw_snd_cash member:
    /// 82 bytes of format fields before the first MPEG frame sync (0xFF FB 50).
    /// read_snd misreads these first u16s as an "extended" Mac 'snd ' header,
    /// reporting a bogus 98385 Hz / 8-bit format — dumping the whole container
    /// as PCM is what produced the static sound in the old export.
    const SULAKE_HEADER: [u8; 82] = [
        0x00, 0x02, 0x00, 0x00, 0x00, 0x01, 0x80, 0x51, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x0e, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0xac, 0x44,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0x3c,
        0x00, 0x00, 0xac, 0x11, 0x40, 0x0e, 0xac, 0x44, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x71,
    ];

    /// A real MPEG1 Layer III frame header (44.1 kHz, 128 kbps) plus payload —
    /// the frame-sync validator in find_mp3_sync must accept it.
    const MP3_SYNC: [u8; 4] = [0xFF, 0xFB, 0x50, 0x00];

    fn write_chunk(tag: &[u8; 4], data: &[u8]) -> Chunk {
        let mut raw = Vec::new();
        raw.extend_from_slice(tag);
        raw.extend_from_slice(&(data.len() as u32).to_be_bytes());
        raw.extend_from_slice(data);
        let mut pos = 0u64;
        let (chunk, _) = read_chunk(&raw, &mut pos).unwrap();
        chunk
    }

    #[test]
    fn write_file_creates_the_folder_and_leaves_unchanged_files_alone() {
        let dir = std::env::temp_dir().join(format!("sparkd-write-file-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sub = dir.join("cast/bitmaps");
        write_file(&sub, "a.pal", "one").unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        fs::File::options().write(true).open(sub.join("a.pal")).unwrap().set_modified(old).unwrap();

        write_file(&sub, "a.pal", "one").unwrap();
        assert_eq!(fs::metadata(sub.join("a.pal")).unwrap().modified().unwrap(), old, "same bytes: not rewritten");
        write_file(&sub, "a.pal", "tw").unwrap();
        assert_eq!(fs::read(sub.join("a.pal")).unwrap(), b"tw");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// An empty bitmap member is real cast content: furniture uses one to say
    /// "no part from this angle" (cubie_chair_b_c_0_1_1_2_0 is 0x0). Dropping it
    /// made the movie fall back to another direction's art — a chair with two
    /// backrests. Chunks outside the cast list are still skipped.
    #[test]
    fn empty_bitmap_members_export_as_a_blank_pixel() {
        let mut spec = vec![0u8; 28];
        spec[0] = 0x80;
        spec[18..22].copy_from_slice(&[0, 12, 0xFF, 0xF8]); // regY 12, regX -8
        spec[23] = 32;
        let mut cast_data = Vec::new();
        for v in [1u32, 4, spec.len() as u32, 0] {
            cast_data.extend_from_slice(&v.to_be_bytes());
        }
        cast_data.extend_from_slice(&spec);

        let mut root = write_chunk(b"RIFX", &[]);
        root.children.push(write_chunk(b"CAS*", &14u32.to_be_bytes()));
        for id in [14, 99] {
            let mut member = write_chunk(b"CASt", &cast_data);
            member.source_id = Some(id);
            root.children.push(member);
        }

        let dir = std::env::temp_dir().join(format!("sparkd-empty-bitmap-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        export_cast_members(&FileIndex::new(&root), &dir, false).unwrap();
        let mut files: Vec<_> = fs::read_dir(dir.join("bitmaps"))
            .expect("the member must be exported")
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        files.sort();
        assert_eq!(files, ["0001_bitmap_member_14.png", "0001_bitmap_member_14.regpoint"]);
        let img = image::open(dir.join("bitmaps/0001_bitmap_member_14.png")).unwrap().to_rgba8();
        assert_eq!((img.dimensions(), img.get_pixel(0, 0).0), ((1, 1), [0, 0, 0, 0]));
        assert_eq!(fs::read_to_string(dir.join("bitmaps/0001_bitmap_member_14.regpoint")).unwrap(), "regX=-8\nregY=12\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sulake_wrapped_mp3_under_snd_tag_exports_clean_mp3() {
        // Container: format-fields header + real MP3 frames + trailing 0xFF
        // padding run (the Sulake wrapper layout found in the Habbo corpus).
        let mut container = Vec::new();
        container.extend_from_slice(&SULAKE_HEADER);
        container.extend_from_slice(&MP3_SYNC);
        container.extend_from_slice(b"\x00\x12\x34\x56\x78\x9a\xbc\xde\xf0");
        container.extend_from_slice(&[0xFF; 8]); // trailing padding

        let dir = std::env::temp_dir().join(format!(
            "sparkd-sound-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        write_sound_chunk(&write_chunk(b"SND ", &container), &dir, "0021_sound_naw_snd_cash")
            .expect("SND-tagged Sulake container must export");

        // The header + padding must be stripped: the file is a standard MP3.
        let out = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect::<Vec<_>>();
        assert_eq!(out, vec!["0021_sound_naw_snd_cash.mp3".to_string()]);
        let bytes = fs::read(dir.join("0021_sound_naw_snd_cash.mp3")).unwrap();
        let mut expected = Vec::new();
        expected.extend_from_slice(&MP3_SYNC);
        expected.extend_from_slice(b"\x00\x12\x34\x56\x78\x9a\xbc\xde\xf0");
        assert_eq!(bytes, expected, "must be the MP3 frames with no header/padding");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_wav_container_passes_through_untouched() {
        // A genuine RIFF/WAVE chunk must be written as-is (not mangled).
        let wav = b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00";
        let dir = std::env::temp_dir().join(format!(
            "sparkd-sound-test-wav-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        write_sound_chunk(&write_chunk(b"ediM", wav), &dir, "0012_sound_tone")
            .expect("plain WAV must export");
        let bytes = fs::read(dir.join("0012_sound_tone.wav")).unwrap();
        assert_eq!(bytes, wav);
        let _ = fs::remove_dir_all(&dir);
    }
}
