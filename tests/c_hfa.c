typedef struct { float x, y; } H;
H c_h(H p) { H r = { p.x + p.y, p.y * 2.0f }; return r; }
