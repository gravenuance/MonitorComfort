fn main() {
    // The layout tests walk the element tree, which needs Slint's debug info; release builds leave it out.
    let debug_info = std::env::var("PROFILE").is_ok_and(|profile| profile == "debug");
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .with_debug_info(debug_info);
    slint_build::compile_with_config("ui/settings.slint", config)
        .expect("Failed to compile ui/settings.slint");
}
