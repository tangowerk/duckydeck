fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    if let Err(e) = slint_build::compile_with_config("ui/editor.slint", config) {
        panic!("compiling the UI failed: {e}");
    }
}
