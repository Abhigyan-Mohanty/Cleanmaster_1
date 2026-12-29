//! Timings and dumps for comparing with the Python version. Only reads.
//! bench tree|dups|measure FOLDER [RUNS]   or   bench dump FOLDER
use cleanmaster::{dups::Duplicates, engine, tree};
use std::time::Instant;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let root = engine::realpath(a[2].as_ref()).unwrap();
    let scan = || tree::scan(&root, &Default::default()).unwrap();
    if a[1] == "dump" {
        let t = scan();
        for i in 0..t.dirs.len() {
            println!("D {} {}", t.dirs[i].size, engine::show(t.path(i as u32)));
        }
        t.big.iter().for_each(|b| println!("B {} {}", b.size, engine::show(&b.path)));
        t.artifacts.iter().for_each(|b| println!("A {} {}", t.dirs[b.1 as usize].size, engine::show(&b.0)));
        let d = Duplicates::default();
        d.run(Duplicates::candidates(&t));
        for g in d.groups.lock().unwrap().iter() {
            println!("G {} {}", g.size, g.files.iter().map(|f| engine::show(&f.path)).collect::<Vec<_>>().join("|"));
        }
        return;
    }
    let t = if a[1] == "dups" { Some(scan()) } else { None };
    for _ in 0..a.get(3).map_or(5, |n| n.parse().unwrap()) {
        let start = Instant::now();
        let what = match a[1].as_str() {
            "tree" => format!("{} files", scan().files),
            "measure" => format!("{} bytes", engine::measure(&[&root], None)),
            _ => {
                let d = Duplicates::default();
                d.run(Duplicates::candidates(t.as_ref().unwrap()));
                let n = d.groups.lock().unwrap().len();
                format!("{n} sets")
            }
        };
        println!("{:.3} s  {what}", start.elapsed().as_secs_f64());
    }
}
