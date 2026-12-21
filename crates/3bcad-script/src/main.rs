//! `3bcad-script macro.rhai`: runs a macro and prints what it built.

fn main() -> anyhow::Result<()> {
    let path = std::env::args()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("usage: 3bcad-script <macro.rhai>"))?;
    for part in threebcad_script::run(&std::fs::read_to_string(&path)?)? {
        println!("{} bodies", part.document().bodies().len());
    }
    Ok(())
}
