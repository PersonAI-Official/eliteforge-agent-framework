[package]
name = "__PACK_CRATE__"
version = "__PACK_VERSION__"
edition = "2024"
publish = false

[lib]
crate-type = ["cdylib"]
test = false

[dependencies]
eliteforge-agent-capability-wasm-sdk = { git = "https://github.com/PersonAI-Official/eliteforge-agent-framework.git", tag = "1.2.0" }
serde_json = "1"

[workspace]

[profile.release]
opt-level = "s"
lto = true
codegen-units = 1
panic = "abort"
strip = true
