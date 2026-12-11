# IL reproducers

ssa_gcm_min.il is a reduced reproducer for an SSA failure that shows up after
the gcm pass:

    function ...ArrayOfTablesSerializer...: t124 is used in @b0 but never
    defined there (SSA) [nuse=1 op=storeb start=0 rpo=@b0 @b27 @b26 @b23
    uses=@b0(226)]

Probe it through the FFI directly (see /tmp/ilprobe, or rebuild an equivalent
binary against qbe-mbt-ffi):

    ilprobe tests/il/ssa_gcm_min.il          # compile_asm
    ilprobe tests/il/ssa_gcm_min.il cfg      # dump the parsed CFG
    ilprobe tests/il/ssa_gcm_min.il trace    # per-stage markers

cfg shows the parsed CFG is complete (43 blocks, full RPO), so the input IL is
fine. trace shows every stage up to and including simplcfg passing, and the
violation only detected after gcm. That points at gvn/gcm.mbt (or its
interaction with fillrpo/filluse), i.e. the port, not the Rust codegen.
