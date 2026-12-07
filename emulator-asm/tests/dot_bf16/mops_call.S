.intel_syntax noprefix
.text
.global call_mops
call_mops:
    push r12
    push r13
    push r14
    mov r12, rsi
    mov r13, 1
    mov r14, 51
    push rdx
    call dot_bf16_mops
    pop rdx
    mov [rdx], r13
    pop r14
    pop r13
    pop r12
    ret
.section .note.GNU-stack,"",%progbits
