#include <stdio.h>
#include <stdint.h>

extern int64_t test(void);

int main(void) {
    int64_t r = test();
    if (r != 0) {
        printf("FAIL: test() returned bitmask %lld\n", (long long)r);
        return 1;
    }
    return 0;
}
