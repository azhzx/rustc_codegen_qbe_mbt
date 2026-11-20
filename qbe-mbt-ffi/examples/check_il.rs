fn main() {
    let path = std::env::args().nth(1).expect("usage: check_il <file>");
    let il = std::fs::read_to_string(&path).unwrap();
    match qbe_mbt_ffi::compile_asm(&il, "m") {
        Ok(asm) => println!("OK asm {} bytes", asm.len()),
        Err(e) => {
            println!("ERR: {}", e);
            std::process::exit(1);
        }
    }
}
