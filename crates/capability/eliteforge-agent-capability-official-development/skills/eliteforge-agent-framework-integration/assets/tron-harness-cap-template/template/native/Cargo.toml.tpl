[package]
name = "__PACK_SLUG__-backend"
version = "__PACK_VERSION__"
edition = "2024"
publish = false

[[bin]]
name = "capability-backend"
path = "src/main.rs"

[dependencies]
async-trait = "0.1"
serde_json = "1"
tokio = { version = "1", features = ["rt-multi-thread", "macros"] }
eliteforge-agent-core = { git = "https://gitee.com/person-ai/eliteforge-agent-framework.git", rev = "b18622621e1303aaafa60cb83f945335b2ba5d04" }
eliteforge-agent-capability-runtime = { git = "https://gitee.com/person-ai/eliteforge-agent-framework.git", rev = "b18622621e1303aaafa60cb83f945335b2ba5d04" }

[profile.release]
strip = "symbols"
