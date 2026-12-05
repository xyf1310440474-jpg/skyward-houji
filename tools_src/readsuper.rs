// 临时工具：读 super 的 group 上限
fn main() {
    let p = std::path::Path::new("/dev/block/by-name/super");
    match skyward_lp::read(p, 0) {
        Ok(md) => {
            println!("geometry: {:?}", md.geometry);
            for g in &md.groups {
                println!("group {}: maximum_size={} ({:.2} GiB)", g.name, g.maximum_size, g.maximum_size as f64/1024.0/1024.0/1024.0);
            }
            let total: u64 = md.groups.iter().map(|g| g.maximum_size).sum();
            println!("TOTAL group max = {} ({:.2} GiB)", total, total as f64/1024.0/1024.0/1024.0);
            let first = md.block_devices.first().unwrap();
            println!("super size = {} ({:.2} GiB)", first.size, first.size as f64/1024.0/1024.0/1024.0);
        }
        Err(e) => eprintln!("ERR {e:#}"),
    }
}
