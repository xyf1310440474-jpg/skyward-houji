//! `lptools`：动态分区（super）的映射与元数据操作。
//!
//! 官改包的安装脚本靠它判断能不能重写 super。没有这个命令，脚本会整段跳过
//! 「写入 super」——刷完重启还是原系统（2026-11-30 真机：
//! `[SKIP] 当前Rec无lptools，跳过动态分区重映射`，之后
//! `install: Ran { wipe_cache: false }` 看着成功，但一个系统分区都没写）。
//!
//! 子命令与参数按 AOSP `system/extras/partition_tools/lptools.cpp` 对齐，
//! 从 YARP TWRP（`YARP-4.0.0-16-sm8850-mainline-*.img`）里那份 `lptools`
//! 的 `strings` 确认过：
//!
//! ```text
//! Usage: <create|remove|resize|replace|map|unmap|free|unlimited-group|clear-cow> ...
//!   create <partition name> <partition size>
//!   remove <partition name>
//!   resize <partition name> <newsize>
//!   replace <original partition name> <new partition name>
//!   map <partition name>
//!   unmap <partition name>
//!   free
//!   unlimited-group <group name>
//!   clear-cow
//! ```
//!
//! 与 AOSP 的差异：`map` 一律建成可写（脚本要往里写镜像）；
//! `clear-cow` 在非 Virtual A/B 或真有快照要合并时直接说清楚为什么不做。

use super::Io;
use anyhow::{bail, Context, Result};
use skyward_block::dm;
use std::ffi::OsString;
use std::path::Path;

/// super 分区。
const SUPER: &str = "/dev/block/by-name/super";

const USAGE: &str = "\
Usage: lptools <create|remove|resize|replace|map|unmap|free|unlimited-group|clear-cow> ...
  create <partition name> <partition size>
  remove <partition name>
  resize <partition name> <newsize>
  replace <original partition name> <new partition name>
  map <partition name>
  unmap <partition name>
  free
  unlimited-group <group name>
  clear-cow";

pub fn run(args: &[OsString], io: &mut Io) -> i32 {
    let words: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    match dispatch(&words, io) {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(io.errors, "lptools: {e:#}");
            1
        }
    }
}

use std::io::Write;

fn dispatch(words: &[String], io: &mut Io) -> Result<()> {
    let (command, rest) = match words.split_first() {
        Some((c, r)) => (c.as_str(), r),
        None => bail!("{USAGE}"),
    };
    let one = |rest: &[String]| -> Result<String> {
        match rest {
            [name] => Ok(name.clone()),
            _ => bail!("{USAGE}"),
        }
    };
    match command {
        "create" => {
            let [name, size] = rest else { bail!("{USAGE}") };
            let size: u64 = size.parse().context("the partition size")?;
            create(name, size, io)
        }
        "remove" => remove(&one(rest)?, io),
        "resize" => {
            let [name, size] = rest else { bail!("{USAGE}") };
            let size: u64 = size.parse().context("the new size")?;
            resize(name, size, io)
        }
        "replace" => {
            let [from, to] = rest else { bail!("{USAGE}") };
            replace(from, to, io)
        }
        "map" => map(&one(rest)?, io),
        "unmap" => unmap(&one(rest)?, io),
        "free" => free(io),
        "unlimited-group" => unlimited_group(&one(rest)?, io),
        "clear-cow" => clear_cow(io),
        other => bail!("{other} is not a command this build knows\n{USAGE}"),
    }
}

/// 该读哪个 metadata slot：与 AOSP 一样跟启动槽走。
fn super_slot() -> Result<u32> {
    Ok(skyward_vab::current_slot()?.context("not an A/B phone")?.number())
}

/// 读元数据、改它、写回同一个 slot。
fn edit<T>(f: impl FnOnce(&mut skyward_lp::Metadata) -> Result<T>) -> Result<T> {
    let slot = super_slot()?;
    let super_dev = Path::new(SUPER);
    let mut md = skyward_lp::read(super_dev, slot).with_context(|| format!("read the metadata of {SUPER}"))?;
    let out = f(&mut md)?;
    skyward_lp::write(super_dev, &md, &[slot]).with_context(|| format!("write the metadata of {SUPER}"))?;
    Ok(out)
}

fn find<'a>(md: &'a skyward_lp::Metadata, name: &str) -> Result<&'a skyward_lp::Partition> {
    md.partitions.iter().find(|p| p.name == name).with_context(|| format!("super names no logical partition {name}"))
}

fn find_mut<'a>(md: &'a mut skyward_lp::Metadata, name: &str) -> Result<&'a mut skyward_lp::Partition> {
    md.partitions.iter_mut().find(|p| p.name == name).with_context(|| format!("super names no logical partition {name}"))
}

/// 建一个逻辑分区，大小按字节给。
///
/// **不写 `Extent::Zero`**：零 extent 的扇区不落在 super 的任何位置上，
/// 往里写的数据会丢。AOSP 的 `create` 是真正分配空间的（`AddPartition`
/// 走 `MetadataBuilder` 的分配器），这里也一样：先放一条没有 extent 的空
/// 分区，再用 `Metadata::resize` 去 super 的空闲区里真拿扇区。
fn create(name: &str, size: u64, io: &mut Io) -> Result<()> {
    if dm::status(name)?.is_some() {
        bail!("{name} is mapped; unmap it before creating it again");
    }
    edit(|md| {
        if md.partitions.iter().any(|p| p.name == name) {
            bail!("super already has a logical partition {name}");
        }
        let group = md.groups.iter().position(|g| g.name == "default").context("super has no default group")?;
        md.partitions.push(skyward_lp::Partition {
            name: name.to_string(),
            attributes: 0,
            group,
            extents: Vec::new(),
        });
        // resize 从 0 长到 size，会去空闲区里真拿扇区；拿不到就报错，
        // 整个 edit 不会写下去（skyward_lp::write 之前就返回了）。
        md.resize(name, size).with_context(|| format!("give {name} {size} bytes of super"))?;
        Ok(())
    })?;
    writeln!(io.output, "created {name} of {size} bytes")?;
    Ok(())
}

/// 删掉一个逻辑分区。
///
/// 拒绝删 `system` 与 `vendor`：recovery 自己就是靠这两个跑起来的
/// （`/mnt/system`、`/vendor` 都从 super 映射），删掉元数据等于把正在用的
/// 东西抽走，重启就进不来。脚本真要换它们该用 `replace`，不是 `remove`。
fn remove(name: &str, io: &mut Io) -> Result<()> {
    ensure_not_live(name, "remove")?;
    if dm::status(name)?.is_some() {
        dm::remove(name).with_context(|| format!("unmap {name} before removing it"))?;
    }
    edit(|md| {
        let at = md.partitions.iter().position(|p| p.name == name).with_context(|| format!("super names no logical partition {name}"))?;
        md.partitions.remove(at);
        Ok(())
    })?;
    writeln!(io.output, "removed {name}")?;
    Ok(())
}

/// 这几个分区是 recovery 自己跑起来要用的，不许被 `remove` 或 `replace` 抽走。
const LIVE: [&str; 2] = ["system", "vendor"];

/// 名字是否指向一个正在用的分区（`system`、`system_a`、`vendor_b` 都算）。
fn is_live(name: &str) -> bool {
    let base = name.strip_suffix("_a").or_else(|| name.strip_suffix("_b")).unwrap_or(name);
    LIVE.contains(&base)
}

fn ensure_not_live(name: &str, what: &str) -> Result<()> {
    if is_live(name) {
        bail!("{name} is what this recovery runs from; {what} it would take the recovery with it");
    }
    Ok(())
}

/// 改一个逻辑分区的大小，走 `Metadata::resize`：它按 liblp 的规矩
/// 缩小丢尾、放大从空闲区拿，组的上限也一并核。
fn resize(name: &str, size: u64, io: &mut Io) -> Result<()> {
    edit(|md| md.resize(name, size).with_context(|| format!("resize {name} to {size} bytes")))?;
    writeln!(io.output, "resized {name} to {size} bytes")?;
    Ok(())
}

fn replace(from: &str, to: &str, io: &mut Io) -> Result<()> {
    // `replace` 只改名字，不动扇区，所以 `to` 是 system/vendor 是正常的
    // （脚本正是用它把新写好的临时分区换回真名）。要护的是 `from` 不能是
    // 一个还在用的分区——那说明脚本搞错了顺序。
    ensure_not_live(from, "rename")?;
    edit(|md| {
        if let Some(at) = md.partitions.iter().position(|p| p.name == to) {
            md.partitions.remove(at);
        }
        let p = find_mut(md, from)?;
        p.name = to.to_string();
        Ok(())
    })?;
    writeln!(io.output, "replaced {from} with {to}")?;
    Ok(())
}

fn map(name: &str, io: &mut Io) -> Result<()> {
    if dm::status(name)?.is_some() {
        writeln!(io.output, "{name} is mapped already")?;
        return Ok(());
    }
    let slot = super_slot()?;
    let md = skyward_lp::read(Path::new(SUPER), slot).with_context(|| format!("read the metadata of {SUPER}"))?;
    let p = find(&md, name)?;
    let devices = device_numbers(&md)?;
    let targets: Vec<dm::Target> = p
        .extents
        .iter()
        .map(|e| match *e {
            skyward_lp::Extent::Linear { sectors, device, sector } => {
                dm::Target::Linear { sectors, device: devices[device], offset: sector }
            }
            skyward_lp::Extent::Zero { sectors } => dm::Target::Zero { sectors },
        })
        .collect();
    // 脚本要往里写镜像，所以不建成只读。
    let device = dm::create(name, &targets, false).with_context(|| format!("map {name}"))?;
    writeln!(io.output, "mapped {name} to {}", device.display())?;
    Ok(())
}

fn unmap(name: &str, io: &mut Io) -> Result<()> {
    match dm::status(name)? {
        None => {
            writeln!(io.output, "{name} is not mapped")?;
            Ok(())
        }
        Some(_) => {
            dm::remove(name).with_context(|| format!("unmap {name}"))?;
            writeln!(io.output, "unmapped {name}")?;
            Ok(())
        }
    }
}

fn free(io: &mut Io) -> Result<()> {
    let slot = super_slot()?;
    let md = skyward_lp::read(Path::new(SUPER), slot)?;
    let used: u64 = md.partitions.iter().flat_map(|p| p.extents.iter()).map(|e| e.sectors()).sum();
    let total: u64 = md.block_devices.iter().map(|d| d.size / 512).sum();
    writeln!(io.output, "super holds {total} sectors, {used} in use, {} free", total.saturating_sub(used))?;
    Ok(())
}

fn unlimited_group(group: &str, io: &mut Io) -> Result<()> {
    edit(|md| {
        let g = md.groups.iter_mut().find(|g| g.name == group).with_context(|| format!("super has no group {group}"))?;
        g.maximum_size = 0;
        Ok(())
    })?;
    writeln!(io.output, "group {group} is unlimited")?;
    Ok(())
}

fn clear_cow(io: &mut Io) -> Result<()> {
    let slot = super_slot()?;
    let md = skyward_lp::read(Path::new(SUPER), slot)?;
    let disabled: Vec<&str> = md
        .partitions
        .iter()
        .filter(|p| p.attributes & skyward_lp::ATTR_DISABLED != 0)
        .map(|p| p.name.as_str())
        .collect();
    if disabled.is_empty() {
        writeln!(io.output, "no snapshot is waiting")?;
        return Ok(());
    }
    bail!("{} is marked disabled, which may be a snapshot waiting to merge; this build does not clear their COW", disabled.join(", "))
}

fn device_numbers(md: &skyward_lp::Metadata) -> Result<Vec<(u32, u32)>> {
    md.block_devices
        .iter()
        .map(|d| {
            let path = Path::new("/dev/block/by-name").join(&d.partition_name);
            skyward_block::devnum(&path).with_context(|| format!("find the number of {}", path.display()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn io() -> (Vec<u8>, Vec<u8>) {
        (Vec::new(), Vec::new())
    }

    #[test]
    fn the_usage_names_every_command_the_aosp_one_takes() {
        for c in ["create", "remove", "resize", "replace", "map", "unmap", "free", "unlimited-group", "clear-cow"] {
            assert!(USAGE.contains(c), "{c} is missing from the usage");
        }
    }

    #[test]
    fn a_command_this_build_does_not_know_says_so_with_the_usage() {
        let (mut out, mut err) = io();
        let mut io = Io { input: &mut std::io::empty(), output: &mut out, errors: &mut err };
        let code = run(&[OsString::from("frobnicate")], &mut io);
        assert_eq!(code, 1);
        let said = String::from_utf8(err).unwrap();
        assert!(said.contains("not a command this build knows"), "{said}");
        assert!(said.contains("Usage: lptools"), "{said}");
    }

    #[test]
    fn each_command_wants_its_own_number_of_words() {
        for args in [
            vec!["create"],
            vec!["create", "system"],
            vec!["remove"],
            vec!["resize", "system"],
            vec!["replace", "a"],
            vec!["map"],
            vec!["unmap"],
            vec!["unlimited-group"],
        ] {
            let (mut out, mut err) = io();
            let mut io = Io { input: &mut std::io::empty(), output: &mut out, errors: &mut err };
            let args: Vec<OsString> = args.into_iter().map(OsString::from).collect();
            assert_eq!(run(&args, &mut io), 1, "{args:?} should be refused");
        }
    }

    #[test]
    fn the_partitions_this_recovery_runs_from_are_never_removed_or_renamed_away() {
        // recovery 的 /mnt/system 与 /vendor 都从 super 映射，删掉元数据
        // 就等于把正在用的东西抽走，重启进不来。
        for name in ["system", "system_a", "system_b", "vendor", "vendor_a", "vendor_b"] {
            assert!(is_live(name), "{name} should count as live");
            assert!(ensure_not_live(name, "remove").is_err(), "{name} must not be removed");
        }
        // 别的分区照常
        for name in ["product", "product_a", "system_dlkm", "mi_ext", "odm"] {
            assert!(!is_live(name), "{name} is not what the recovery runs from");
            assert!(ensure_not_live(name, "remove").is_ok(), "{name} may be removed");
        }
    }

    #[test]
    fn a_size_that_is_not_a_number_is_refused_before_anything_is_written() {
        let (mut out, mut err) = io();
        let mut io = Io { input: &mut std::io::empty(), output: &mut out, errors: &mut err };
        let code = run(&[OsString::from("create"), OsString::from("system"), OsString::from("big")], &mut io);
        assert_eq!(code, 1);
        assert!(String::from_utf8(err).unwrap().contains("the partition size"));
    }
}
