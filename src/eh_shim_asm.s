	.build_version macos, 11, 0
	.section	__TEXT,__text,regular,pure_instructions
	.globl	___rust_try                     ; -- Begin function __rust_try
	.weak_definition	___rust_try
	.p2align	2
___rust_try:                            ; @__rust_try
Lfunc_begin0:
	.cfi_startproc
	.cfi_personality 155, _rust_eh_personality
	.cfi_lsda 16, Lexception0
; %bb.0:
	stp	x21, x20, [sp, #-48]!           ; 16-byte Folded Spill
	stp	x19, x29, [sp, #16]             ; 16-byte Folded Spill
	str	x30, [sp, #32]                  ; 8-byte Spill
	add	x29, sp, #32
	.cfi_def_cfa w29, 16
	.cfi_offset w30, -16
	.cfi_offset w29, -24
	.cfi_offset w19, -32
	.cfi_offset w20, -40
	.cfi_offset w21, -48
	mov	x19, x2                         ; catch_fn
	mov	x20, x1                         ; data
	mov	x8, x0                          ; try_fn
Ltmp0:
	mov	x0, x1
	blr	x8
Ltmp1:
; %bb.1:
	mov	w0, #0                          ; =0x0
LBB0_2:
	ldr	x30, [sp, #32]                  ; 8-byte Folded Reload
	ldp	x19, x29, [sp, #16]             ; 16-byte Folded Reload
	ldp	x21, x20, [sp], #48             ; 16-byte Folded Reload
	ret
LBB0_3:
Ltmp2:
	; The Itanium/AAPCS64 unwinder enters a landing pad with x0 = the raw
	; _Unwind_Exception*, i.e. __builtin_eh_pointer(0) -- for Rust panics that
	; is exactly *mut panic_unwind::Exception (its _uwe field is at offset 0).
	; __rust_panic_cleanup() casts it straight back to *mut Exception, so this
	; MUST be the untouched landing-pad pointer: __cxa_begin_catch() returns
	; the pointer *past* the unwinder header (+0x20 here) for a foreign (Rust)
	; exception, which makes cleanup() read a garbage Box<dyn Any>. Do not call
	; __cxa_begin_catch()/__cxa_end_catch() here either: they would book-keep
	; a __cxa_exception header in front of Rust's allocation (heap corruption).
	; This mirrors LLVM's codegen_gnu_try and cg_gcc's codegen_gnu_try, which
	; only read the exception pointer and call the catch function.
	mov	x21, x0
Ltmp3:
	mov	x1, x21
Ltmp4:
; %bb.4:
Ltmp5:
	mov	x0, x20
	blr	x19
Ltmp6:
; %bb.5:
	mov	w0, #1                          ; =0x1
	b	LBB0_2
LBB0_6:
Ltmp7:
	mov	x19, x0
Ltmp8:
Ltmp9:
LBB0_7:
	mov	x0, x19
	bl	__Unwind_Resume
LBB0_8:
Ltmp10:
	bl	___clang_call_terminate
Lfunc_end0:
	.cfi_endproc
	.section	__TEXT,__gcc_except_tab
	.p2align	2, 0x0
GCC_except_table0:
Lexception0:
	.byte	255                             ; @LPStart Encoding = omit
	.byte	155                             ; @TType Encoding = indirect pcrel sdata4
	.uleb128 Lttbase0-Lttbaseref0
Lttbaseref0:
	.byte	1                               ; Call site Encoding = uleb128
	.uleb128 Lcst_end0-Lcst_begin0
Lcst_begin0:
	.uleb128 Ltmp0-Lfunc_begin0             ; >> Call Site 1 <<
	.uleb128 Ltmp1-Ltmp0                    ;   Call between Ltmp0 and Ltmp1
	.uleb128 Ltmp2-Lfunc_begin0             ;     jumps to Ltmp2
	.byte	1                               ;   On action: 1
	.uleb128 Ltmp1-Lfunc_begin0             ; >> Call Site 2 <<
	.uleb128 Ltmp3-Ltmp1                    ;   Call between Ltmp1 and Ltmp3
	.byte	0                               ;     has no landing pad
	.byte	0                               ;   On action: cleanup
	.uleb128 Ltmp3-Lfunc_begin0             ; >> Call Site 3 <<
	.uleb128 Ltmp6-Ltmp3                    ;   Call between Ltmp3 and Ltmp6
	.uleb128 Ltmp7-Lfunc_begin0             ;     jumps to Ltmp7
	.byte	0                               ;   On action: cleanup
	.uleb128 Ltmp6-Lfunc_begin0             ; >> Call Site 4 <<
	.uleb128 Ltmp8-Ltmp6                    ;   Call between Ltmp6 and Ltmp8
	.byte	0                               ;     has no landing pad
	.byte	0                               ;   On action: cleanup
	.uleb128 Ltmp8-Lfunc_begin0             ; >> Call Site 5 <<
	.uleb128 Ltmp9-Ltmp8                    ;   Call between Ltmp8 and Ltmp9
	.uleb128 Ltmp10-Lfunc_begin0            ;     jumps to Ltmp10
	.byte	1                               ;   On action: 1
	.uleb128 Ltmp9-Lfunc_begin0             ; >> Call Site 6 <<
	.uleb128 Lfunc_end0-Ltmp9               ;   Call between Ltmp9 and Lfunc_end0
	.byte	0                               ;     has no landing pad
	.byte	0                               ;   On action: cleanup
Lcst_end0:
	.byte	1                               ; >> Action Record 1 <<
                                        ;   Catch TypeInfo 1
	.byte	0                               ;   No further actions
	.p2align	2, 0x0
                                        ; >> Catch TypeInfos <<
	.long	0                               ; TypeInfo 1
Lttbase0:
	.p2align	2, 0x0
                                        ; -- End function
	.section	__TEXT,__text,regular,pure_instructions
	.private_extern	___clang_call_terminate ; -- Begin function __clang_call_terminate
	.globl	___clang_call_terminate
	.weak_def_can_be_hidden	___clang_call_terminate
	.p2align	2
___clang_call_terminate:                ; @__clang_call_terminate
	.cfi_startproc
; %bb.0:
	stp	x29, x30, [sp, #-16]!           ; 16-byte Folded Spill
	mov	x29, sp
	.cfi_def_cfa w29, 16
	.cfi_offset w30, -8
	.cfi_offset w29, -16
	bl	___cxa_begin_catch
	bl	__ZSt9terminatev
	.cfi_endproc
                                        ; -- End function
.subsections_via_symbols
