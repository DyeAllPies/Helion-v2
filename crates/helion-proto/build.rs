// build.rs — compile coordinator.proto and node.proto into tonic client/server
// stubs (CoordinatorService, NodeService). Generated code is written to
// $OUT_DIR and included via the `tonic::include_proto!("helion")` macro in
// src/lib.rs.
//
// runtime.proto is deliberately excluded here: it's the Go<->Rust IPC
// contract compiled separately by crates/helion-runtime/build.rs (see
// Makefile's PROTO_FILES comment for why it can't share a codegen pass with
// coordinator.proto/node.proto).

fn main() {
    tonic_build::configure()
        .build_client(true)
        .build_server(true)
        .compile_protos(
            &["../../proto/coordinator.proto", "../../proto/node.proto"],
            &["../../proto"],
        )
        .expect("tonic_build failed — ensure proto/coordinator.proto and proto/node.proto exist");
}
