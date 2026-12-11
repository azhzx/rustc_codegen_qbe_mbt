//! A minimal proc-macro crate: one function-like macro that generates a
//! function and one derive that implements a trait. Both exercise the
//! `proc_macro` bridge, which passes its values as C-ABI aggregates and is
//! partly host-built (libproc_macro comes from the LLVM-compiled toolchain).
use proc_macro::TokenStream;

#[proc_macro]
pub fn make_fn(input: TokenStream) -> TokenStream {
    let expr = input.to_string();
    format!("pub fn generated() -> u64 {{ {expr} }}").parse().unwrap()
}

#[proc_macro_derive(Named)]
pub fn derive_named(input: TokenStream) -> TokenStream {
    let src = input.to_string();
    let mut name = String::new();
    let mut take = false;
    for tok in src.split_whitespace() {
        if take {
            name = tok
                .trim_matches(|c: char| !c.is_alphanumeric() && c != '_')
                .to_string();
            break;
        }
        if tok == "struct" || tok == "enum" {
            take = true;
        }
    }
    format!("impl Named for {name} {{ fn name(&self) -> &'static str {{ \"{name}\" }} }}")
        .parse()
        .unwrap()
}
