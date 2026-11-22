typedef struct { float a,b,c,d; } H;
H c_h4(H p){ H r={p.a+p.b+p.c+p.d,p.b,p.c,p.d}; return r; }
