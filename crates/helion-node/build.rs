// build.rs — compile proto/runtime.proto (the node<->runtime UDS IPC
// contract) into Rust types via prost-build. Mirrors
// crates/helion-runtime/build.rs; kept separate (own OUT_DIR) since the
// two binaries don't share a crate.

fn main() {
    prost_build::compile_protos(&["../../proto/runtime.proto"], &["../../proto"])
        .expect("prost_build failed — ensure proto/runtime.proto exists");
}
