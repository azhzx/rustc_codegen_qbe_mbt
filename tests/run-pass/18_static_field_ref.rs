
#![no_std]

// 模拟 std 中 ReentrantMutex 的结构
#[repr(C)]
struct Opaque {
    _data: usize,
}

struct Wrapper {
    inner: Opaque,
}

static GLOBAL: Wrapper = Wrapper {
    inner: Opaque { _data: 0x12345678 },
};

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[no_mangle]
pub extern "C" fn test() -> i64 {
    // 获取静态变量中字段的地址
    let ptr: *const Opaque = &GLOBAL.inner;
    
    // 读取 _data 字段的值
    unsafe {
        let addr = ptr as usize;
        let value = (*ptr)._data;
        
        // 如果地址计算正确，value 应该等于 0x12345678
        if value == 0x12345678 {
            0  // 成功
        } else {
            value as i64  // 返回错误的值
        }
    }
}
