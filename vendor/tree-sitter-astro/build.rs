fn main() {
    let mut c = cc::Build::new();
    c.std("c11").include("src").warnings(false);
    #[cfg(target_env = "msvc")]
    c.flag("-utf-8");
    c.file("src/parser.c").file("src/scanner.c");
    c.compile("tree-sitter-astro");
    println!("cargo:rerun-if-changed=src");
}
