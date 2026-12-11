#include <stdio.h>
#include <stdint.h>

/* These run-pass tests link the rustup (panic=unwind) core, whose panic
 * machinery references _rust_eh_personality. Under -Cpanic=abort it is never
 * called, so a weak stub satisfies the linker without clashing with tests that
 * define their own rust_eh_personality (e.g. 21_c_hfa.rs). */
__attribute__((weak)) void rust_eh_personality(void) {}

extern int64_t test(void);

int main(void) {
    int64_t r = test();
    if (r != 0) {
        printf("FAIL: test() returned bitmask %lld\n", (long long)r);
        return 1;
    }
    return 0;
}
