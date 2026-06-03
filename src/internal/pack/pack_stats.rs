use crate::{
    errors::GitError, hash::get_hash_kind, internal::object::types::ObjectType,
    utils::CountingReader,
};
use flate2::bufread::ZlibDecoder;
use std::{
    fs::File,
    io::{self, BufRead, Read},
    path::Path,
};
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct PackStats {
    pub total: usize,
    pub commits: usize,
    pub trees: usize,
    pub blobs: usize,
    pub tags: usize,
    pub deltas: usize,
}
pub fn pack_stats(path: &Path) -> Result<PackStats, GitError> {
    let f = File::open(path)?;
    let mut reader = io::BufReader::new(f);
    pack_stats_from_reader(&mut reader)
}
pub fn pack_stats_from_reader<R: BufRead + Send>(reader: &mut R) -> Result<PackStats, GitError> {
    read_magic_and_version(reader)?;
    let object_num = read_object_count(reader)?;
    let mut stats = PackStats::default();
    for _ in 0..object_num {
        let (obj_type, size) = read_type_and_size(reader)?;
        stats.total += 1;
        match obj_type {
            ObjectType::Commit => {
                stats.commits += 1;
                skip_zlib_data(reader, size)?;
            }
            ObjectType::Tree => {
                stats.trees += 1;
                skip_zlib_data(reader, size)?;
            }
            ObjectType::Blob => {
                stats.blobs += 1;
                skip_zlib_data(reader, size)?;
            }
            ObjectType::Tag => {
                stats.tags += 1;
                skip_zlib_data(reader, size)?;
            }
            ObjectType::OffsetDelta | ObjectType::OffsetZstdelta => {
                stats.deltas += 1;
                let _delta_off = read_offset_varint(reader)?;
                skip_zlib_data(reader, size)?;
            }
            ObjectType::HashDelta => {
                stats.deltas += 1;

                let hash_len = get_hash_kind().size();
                skip_bytes(reader, hash_len)?;
                skip_zlib_data(reader, size)?;
            }
            other => {
                return Err(GitError::InvalidPackFile(format!(
                    "AI对象类型`{other}`不能出现在pack文件中"
                )));
            }
        }
    }
    Ok(stats)
}
fn read_magic_and_version<R: Read>(reader: &mut R) -> Result<(), GitError> {
    let mut magic = [0u8; 4];
    if let Err(e) = reader.read_exact(&mut magic) {
        return Err(GitError::InvalidPackFile(format!(
            "读取magic标识符时出错：{e}"
        )));
    }
    if magic != *b"PACK" {
        return Err(GitError::InvalidPackHeader(format!(
            "{},{},{},{}",
            magic[0], magic[1], magic[2], magic[3]
        )));
    }
    let mut version_bytes = [0u8; 4];
    if let Err(e) = reader.read_exact(&mut version_bytes) {
        return Err(GitError::InvalidPackFile(format!("读取版本号时出错：{e}")));
    }
    let version = u32::from_be_bytes(version_bytes);
    if version != 2 {
        return Err(GitError::InvalidPackFile(format!(
            "版本号是{version}，不是2"
        )));
    }
    Ok(())
}
fn read_object_count<R: Read>(reader: &mut R) -> Result<u32, GitError> {
    let mut bytes = [0u8; 4];
    reader
        .read_exact(&mut bytes)
        .map_err(|e| GitError::InvalidPackFile(format!("读取对象数时出错：{e}")))?;
    Ok(u32::from_be_bytes(bytes))
}
fn read_type_and_size<R: Read>(reader: &mut R) -> Result<(ObjectType, usize), GitError> {
    // 一次读一个字节，这样可以在变长整数结束时立即停止
    let mut first = [0u8; 1];
    reader
        .read_exact(&mut first)
        .map_err(|e| GitError::InvalidPackFile(format!("读取对象头时出错：{e}")))?;
    let first = first[0];
    let type_bits = (first & 0b0111_0000) >> 4;
    let obj_type = ObjectType::from_pack_type_u8(type_bits)?;
    let mut size: u64 = (first & 0b0000_1111) as u64;
    let mut shift: u32 = 4;
    let mut continuation = (first & 0b1000_0000) != 0;
    while continuation {
        let mut next = [0u8; 1];
        reader
            .read_exact(&mut next)
            .map_err(|e| GitError::InvalidPackFile(format!("读取对象大小时出错：{e}")))?;
        let next = next[0];
        size |= ((next & 0b0111_1111) as u64) << shift;
        shift += 7;
        continuation = (next & 0b1000_0000) != 0;
    }
    Ok((obj_type, size as usize))
}
fn read_offset_varint<R: Read>(reader: &mut R) -> Result<u64, GitError> {
    let mut value: u64 = 0;
    loop {
        let mut byte = [0u8; 1];
        reader
            .read_exact(&mut byte)
            .map_err(|e| GitError::InvalidPackFile(format!("读取偏移量变整数时出错：{e}")))?;
        let byte = byte[0];
        let low7 = (byte & 0b0111_1111) as u64;
        let more = (byte & 0b1000_0000) != 0;
        value = (value << 7) | low7;
        if !more {
            return Ok(value);
        }
        value = value
            .checked_add(1)
            .ok_or_else(|| GitError::InvalidPackFile("偏移量变整数溢出".to_string()))?;
    }
}
fn skip_bytes<R: Read>(reader: &mut R, n: usize) -> Result<(), GitError> {
    let mut sink = io::sink();
    let mut limited = reader.take(n as u64);
    io::copy(&mut limited, &mut sink)
        .map_err(|e| GitError::InvalidPackFile(format!("跳过字节时出错：{e}")))?;
    if limited.limit() != 0 {
        return Err(GitError::InvalidPackFile(format!(
            "预期跳过 {n} 字节，仅剩余 {}",
            n - limited.limit() as usize
        )));
    }
    Ok(())
}
fn skip_zlib_data<R: BufRead + Send>(
    reader: &mut R,
    expected_size: usize,
) -> Result<u64, GitError> {
    let mut counting = CountingReader::new(reader);
    let copied = {
        let mut deflate = ZlibDecoder::new(&mut counting);
        let mut sink = io::sink();
        match io::copy(&mut deflate, &mut sink) {
            Ok(n) => n,
            Err(e) => {
                return Err(GitError::InvalidPackFile(format!("解压缩错误：{e}")));
            }
        }
    };
    if copied as usize != expected_size {
        return Err(GitError::InvalidPackFile(format!(
            "对象大小 {copied} 与预期大小 {expected_size} 不匹配"
        )));
    }
    Ok(counting.bytes_read)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::{HashKind, set_hash_kind_for_test};
    use std::fs;
    use std::path::PathBuf;
    use tempfile::tempdir;
    fn packs_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/packs")
    }
    fn find_pack(prefix: &str) -> PathBuf {
        let dir = packs_dir();
        for entry in fs::read_dir(&dir).expect("读取 pack 目录失败") {
            let entry = entry.expect("目录条目读取错误");
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(prefix) && name.ends_with(".pack") {
                return entry.path();
            }
        }
        panic!("找不到前缀为 `{prefix}` 的 pack 文件于 {:?}", dir);
    }
    #[test]
    fn test_pack_stats_invalid_magic() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("bad-magic.pack");
        std::fs::write(&p, b"XXXX\x00\x00\x00\x02\x00\x00\x00\x00").unwrap();
        let err = pack_stats(&p).expect_err("魔术头错误");
        assert!(
            matches!(err, GitError::InvalidPackHeader(_)),
            "预期返回 InvalidPackHeader 错误，得到 {err:?}"
        );
    }
    #[test]
    fn test_pack_stats_small_sha1() {
        let _guard = set_hash_kind_for_test(HashKind::Sha1);
        let pack_path = find_pack("small-sha1");
        let stats = pack_stats(&pack_path).expect("解析 pack 文件失败");
        assert!(stats.total > 0, "预期至少有一个对象");
        let sum = stats.commits + stats.trees + stats.blobs + stats.tags + stats.deltas;
        assert_eq!(
            stats.total, sum,
            "各类型对象数之和必须等于总数：total={} 但 commits={} + trees={} + blobs={} + tags={} + deltas={}",
            stats.total, stats.commits, stats.trees, stats.blobs, stats.tags, stats.deltas
        );
    }
}
