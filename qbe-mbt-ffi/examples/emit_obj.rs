fn main() {
    let path = std::env::args()
        .nth(1)
        .expect("usage: emit_obj <il> <out.o>");
    let out = std::env::args()
        .nth(2)
        .expect("usage: emit_obj <il> <out.o>");
    let il = std::fs::read_to_string(&path).unwrap();
    match qbe_mbt_ffi::compile_object(&il) {
        Ok(bytes) => {
            std::fs::write(&out, bytes).unwrap();
            println!("wrote {} bytes", std::fs::metadata(&out).unwrap().len());
        }
        Err(e) => {
            eprintln!("ERR: {e}");
            std::process::exit(1);
        }
    }
}
