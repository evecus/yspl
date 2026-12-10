//! Web WASM 引擎（原 ysp-engine.js 的 Rust 1:1 重写）
//!
//! 原 Node 版通过内嵌的 KEYGEN / TICKET 两个 WASM 模块生成央视频 Web 端的
//! 密钥（rnd / signature）与票据（ticket），模拟网页播放器从
//! www.yangshipin.cn / player-api.yangshipin.cn / h5access.yangshipin.cn 取流。
//!
//! 本模块把 JS 胶水逻辑全部重写为 Rust：
//! - WASM 二进制经 include_bytes! 内嵌进二进制文件，运行时由 wasmtime 加载；
//! - 原版全部 HTTP 路由 (/health、/all.m3u、/segment、/live/{slug}.m3u8、
//!   /{slug}.m3u8、/replay-segment.ts) 在本进程内以 axum 实现；
//! - 不再依赖 Node.js 伴生进程。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use cbc::cipher::{block_padding::Pkcs7, BlockModeEncrypt, KeyIvInit};
use md5::{Digest, Md5};
use rand::Rng;
use serde_json::{json, Value};
use url::form_urlencoded;

use wasmi::AsContextMut;

use crate::state::AppState;

// ---------------------------------------------------------------------------
// 内嵌 WASM 模块（从原 ysp-engine.js 中的 KEYGEN_B64 / TICKET_B64 提取）
// ---------------------------------------------------------------------------

static KEYGEN_WASM: &[u8] = include_bytes!("../wasm/keygen.wasm");
static TICKET_WASM: &[u8] = include_bytes!("../wasm/ticket.wasm");

struct EngineCtx {
    engine: wasmi::Engine,
    keygen: wasmi::Module,
    ticket: wasmi::Module,
}

static ENGINE_CTX: OnceLock<EngineCtx> = OnceLock::new();

fn engine_ctx() -> &'static EngineCtx {
    ENGINE_CTX.get_or_init(|| {
        let engine = wasmi::Engine::default();
        let keygen = wasmi::Module::new(&engine, KEYGEN_WASM).expect("keygen wasm 编译失败");
        let ticket = wasmi::Module::new(&engine, TICKET_WASM).expect("ticket wasm 编译失败");
        EngineCtx { engine, keygen, ticket }
    })
}

const ENGINE_VERSION: &str = "11.3";
const YSPAPPID: &str = "519748109";
const APP_VER: &str = "V1.0.0";
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/148.0.0.0 Safari/537.36";

const TIME_WINDOW_PARAMS: [&str; 9] = [
    "playseek", "start", "end", "utc", "lutc", "starttime", "endtime", "catchup", "timeshift",
];

// ---------------------------------------------------------------------------
// WASM：KEYGEN 模块（生成 token rnd 与播放签名）
// ---------------------------------------------------------------------------

pub struct KeygenState {
    pub guid: String,
    pub yspappid: String,
    pub version: String,
    pub host: String,
    pub protocol: String,
    pub token: String,
    pub input: String,
    pub ts: String,
}

impl KeygenState {
    fn values(&self) -> HashMap<&'static str, String> {
        HashMap::from([
            ("cctvh5openapi.state.guid", self.guid.clone()),
            ("cctvh5openapi.state.yspappid", self.yspappid.clone()),
            ("cctvh5openapi.state.version", self.version.clone()),
            ("window.location.host", self.host.clone()),
            ("window.location.protocol", self.protocol.clone()),
            ("cctvh5openapi.state.token", self.token.clone()),
            ("cctvh5openapi.state.input", self.input.clone()),
            ("cctvh5openapi.state.ts", self.ts.clone()),
        ])
    }
}

struct KeygenHeap {
    /// JS: `new Array(132).fill(null)`，129='null' 130='true' 131='false'
    slots: Vec<Option<String>>,
}

impl KeygenHeap {
    fn new() -> Self {
        let mut slots = vec![None; 132];
        slots[129] = Some("null".to_string());
        slots[130] = Some("true".to_string());
        slots[131] = Some("false".to_string());
        KeygenHeap { slots }
    }
}

pub struct Keygen {
    store: wasmi::Store<KeygenHeap>,
    memory: wasmi::Memory,
    get_token_rnd: wasmi::Func,
    get_signature: wasmi::Func,
    free: wasmi::Func,
    add_to_stack_pointer: wasmi::Func,
}

impl Keygen {
    /// 对齐 JS runKeygen：每次调用新建一个 wasm 实例。
    pub fn new(state: &KeygenState) -> Result<Self, String> {
        let ctx = engine_ctx();
        let mut store = wasmi::Store::new(&ctx.engine, KeygenHeap::new());

        let mut linker = wasmi::Linker::<KeygenHeap>::new(&ctx.engine);

        // __wbg_get_9c1840f7ecd81363(ptr, len) -> idx
        let values = state.values();
        linker
            .func_wrap(
                "wbg",
                "__wbg_get_9c1840f7ecd81363",
                move |mut caller: wasmi::Caller<'_, KeygenHeap>, ptr: i32, len: i32| -> i32 {
                    let memory = caller
                        .get_export("memory")
                        .and_then(|e| e.into_memory())
                        .expect("keygen memory export");
                    let mut buf = vec![0u8; len.max(0) as usize];
                    let _ = memory.read(&caller, ptr.max(0) as usize, &mut buf);
                    let key = String::from_utf8_lossy(&buf).to_string();
                    let val = values.get(key.as_str()).cloned().unwrap_or_default();
                    let heap = caller.data_mut();
                    heap.slots.push(Some(val));
                    (heap.slots.len() - 1) as i32
                },
            )
            .map_err(|e| e.to_string())?;

        // __wbindgen_string_get(out_ptr, obj_idx)
        linker
            .func_wrap(
                "wbg",
                "__wbindgen_string_get",
                |mut caller: wasmi::Caller<'_, KeygenHeap>, out_ptr: i32, obj_idx: i32| {
                    let memory = caller
                        .get_export("memory")
                        .and_then(|e| e.into_memory())
                        .expect("keygen memory export");
                    let val = caller.data().slots.get(obj_idx.max(0) as usize).cloned().flatten();
                    let mut ptr: i32 = 0;
                    let mut len: i32 = 0;
                    if let Some(s) = val {
                        let b = s.into_bytes();
                        len = b.len() as i32;
                        let malloc = caller
                            .get_export("__wbindgen_malloc")
                            .and_then(|e| e.into_func())
                            .expect("keygen malloc export");
                        let mut ret = [wasmi::Val::I32(0)];
                        malloc
                            .call(&mut caller, &[wasmi::Val::I32(len), wasmi::Val::I32(1)], &mut ret)
                            .expect("malloc call");
                        ptr = ret[0].i32().unwrap_or(0);
                        if len > 0 {
                            let _ = memory.write(&mut caller, ptr.max(0) as usize, &b[..len as usize]);
                        }
                    }
                    let op = out_ptr as usize;
                    let _ = memory.write(&mut caller, op, &(ptr).to_le_bytes());
                    let _ = memory.write(&mut caller, op + 4, &(len).to_le_bytes());
                },
            )
            .map_err(|e| e.to_string())?;

        // __wbindgen_object_drop_ref(idx)
        linker
            .func_wrap(
                "wbg",
                "__wbindgen_object_drop_ref",
                |mut caller: wasmi::Caller<'_, KeygenHeap>, idx: i32| {
                    if idx >= 132 {
                        let heap = caller.data_mut();
                        if (idx as usize) < heap.slots.len() {
                            heap.slots[idx as usize] = None;
                        }
                    }
                },
            )
            .map_err(|e| e.to_string())?;

        let instance = linker
            .instantiate(&mut store, &ctx.keygen)
            .and_then(|pre| pre.start(&mut store))
            .map_err(|e| e.to_string())?;

        let mut get = |name: &str| -> Result<wasmi::Func, String> {
            instance
                .get_export(&mut store, name)
                .and_then(|e| e.into_func())
                .ok_or_else(|| format!("keygen 缺少导出 {name}"))
        };

        let get_token_rnd = get("get_token_rnd")?;
        let get_signature = get("get_signature")?;
        // 仅校验导出存在；malloc 由 wasm 内部调用，宿主侧不直接使用
        get("__wbindgen_malloc")?;
        let free = get("__wbindgen_free")?;
        let add_to_stack_pointer = get("__wbindgen_add_to_stack_pointer")?;
        let memory = instance
            .get_export(&mut store, "memory")
            .and_then(|e| e.into_memory())
            .ok_or("keygen 缺少 memory 导出")?;

        Ok(Keygen {
            store,
            memory,
            get_token_rnd,
            get_signature,
            free,
            add_to_stack_pointer,
        })
    }

    /// 对齐 JS callStringExport：经栈指针返回区读取字符串。
    fn call_string_export(&mut self, f: &wasmi::Func) -> Result<String, String> {
        let mut ret = [wasmi::Val::I32(0)];
        self.add_to_stack_pointer
            .call(&mut self.store, &[wasmi::Val::I32(-16)], &mut ret)
            .map_err(|e| e.to_string())?;
        let ret_ptr = ret[0].i32().unwrap_or(0) as usize;

        let n_results = f.ty(&self.store).results().len();
        let mut results: Vec<wasmi::Val> = (0..n_results).map(|_| wasmi::Val::I32(0)).collect();
        f.call(&mut self.store, &[wasmi::Val::I32(ret_ptr as i32)], &mut results)
            .map_err(|e| e.to_string())?;

        let mut hdr = [0u8; 8];
        self.memory
            .read(&self.store, ret_ptr, &mut hdr)
            .map_err(|e| e.to_string())?;
        let ptr = i32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let len = i32::from_le_bytes(hdr[4..8].try_into().unwrap());

        self.add_to_stack_pointer
            .call(&mut self.store, &[wasmi::Val::I32(16)], &mut [wasmi::Val::I32(0)])
            .map_err(|e| e.to_string())?;

        let s = if ptr > 0 && len >= 0 {
            let mut buf = vec![0u8; len as usize];
            self.memory
                .read(&self.store, ptr as usize, &mut buf)
                .map_err(|e| e.to_string())?;
            String::from_utf8_lossy(&buf).into_owned()
        } else {
            String::new()
        };

        if ptr > 0 && len >= 0 {
            self.free
                .call(
                    &mut self.store,
                    &[wasmi::Val::I32(ptr), wasmi::Val::I32(len), wasmi::Val::I32(1)],
                    &mut [],
                )
                .map_err(|e| e.to_string())?;
        }
        Ok(s)
    }

    pub fn get_rnd(&mut self) -> Result<String, String> {
        let f = self.get_token_rnd;
        self.call_string_export(&f)
    }

    pub fn get_sign(&mut self) -> Result<String, String> {
        let f = self.get_signature;
        self.call_string_export(&f)
    }
}

// ---------------------------------------------------------------------------
// WASM：TICKET 模块（生成 yspticket 播放票据）
// ---------------------------------------------------------------------------

struct TicketEnv {
    memory: Option<wasmi::Memory>,
}

impl TicketEnv {
    fn memory(&self) -> wasmi::Memory {
        self.memory.expect("ticket memory 已初始化")
    }
}

fn now_ms() -> u128 {
    #[cfg(test)]
    {
        let f = tests::FIXED_NOW_MS.load(std::sync::atomic::Ordering::SeqCst);
        if f != 0 {
            return f as u128;
        }
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// 对齐 JS buildTicket。
pub fn build_ticket(pid: &str, auth_ts: &str, cnlid: &str, guid: &str) -> Result<String, String> {
    let ctx = engine_ctx();
    let mut store = wasmi::Store::new(&ctx.engine, TicketEnv { memory: None });
    let memory = wasmi::Memory::new(
        store.as_context_mut(),
        wasmi::MemoryType::new(256, Some(256)).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    store.data_mut().memory = Some(memory);

    let table = wasmi::Table::new(
        store.as_context_mut(),
        wasmi::TableType::new(wasmi::core::ValType::FuncRef, 743, Some(743)),
        wasmi::Val::default(wasmi::core::ValType::FuncRef),
    )
    .map_err(|e| e.to_string())?;

    let mut linker = wasmi::Linker::<TicketEnv>::new(&ctx.engine);
    linker.define("a", "a", memory).map_err(|e| e.to_string())?;
    linker.define("a", "b", table).map_err(|e| e.to_string())?;

    // a.c: (i32,i32,i32)->i32  => 0
    linker.func_wrap("a", "c", |_a: i32, _b: i32, _c: i32| 0i32).map_err(|e| e.to_string())?;
    // a.d: (ptr)->i32  写入当前秒级时间戳
    linker
        .func_wrap("a", "d", |mut caller: wasmi::Caller<'_, TicketEnv>, ptr: i32| -> i32 {
            let now = (now_ms() / 1000) as i32;
            if ptr != 0 {
                let _ = caller.data().memory().write(&mut caller, ptr as usize, &now.to_le_bytes());
            }
            now
        })
        .map_err(|e| e.to_string())?;
    // a.e: ()->i32 => 42
    linker.func_wrap("a", "e", || 42i32).map_err(|e| e.to_string())?;
    // a.f / a.g: (i32)->i32 => 0
    linker.func_wrap("a", "f", |_x: i32| 0i32).map_err(|e| e.to_string())?;
    linker.func_wrap("a", "g", |_x: i32| 0i32).map_err(|e| e.to_string())?;
    // a.h: ()->i32 => 0
    linker.func_wrap("a", "h", || 0i32).map_err(|e| e.to_string())?;
    // a.i: (i32,i32)->i32  JS: (ptr) 写入 s / us（第二参数未使用）
    linker
        .func_wrap("a", "i", |mut caller: wasmi::Caller<'_, TicketEnv>, ptr: i32, _prec: i32| -> i32 {
            let now = now_ms();
            let s = (now / 1000) as u32 as i32;
            let us = ((now % 1000) * 1000) as u32 as i32;
            let m = caller.data().memory();
            let _ = m.write(&mut caller, ptr as usize, &s.to_le_bytes());
            let _ = m.write(&mut caller, (ptr + 4) as usize, &us.to_le_bytes());
            0
        })
        .map_err(|e| e.to_string())?;
    // a.j: (clk, tp)->i32  写入 s / ns
    linker
        .func_wrap("a", "j", |mut caller: wasmi::Caller<'_, TicketEnv>, _clk: i32, tp: i32| -> i32 {
            let now = now_ms();
            let s = (now / 1000) as u32 as i32;
            let ns = ((now % 1000) * 1_000_000) as u32 as i32;
            let m = caller.data().memory();
            let _ = m.write(&mut caller, tp as usize, &s.to_le_bytes());
            let _ = m.write(&mut caller, (tp + 4) as usize, &ns.to_le_bytes());
            0
        })
        .map_err(|e| e.to_string())?;
    // a.k / a.l: (i32,i32)->i32 => 0
    linker.func_wrap("a", "k", |_a: i32, _b: i32| 0i32).map_err(|e| e.to_string())?;
    linker.func_wrap("a", "l", |_a: i32, _b: i32| 0i32).map_err(|e| e.to_string())?;
    // a.m: (i32,i32,i32,i32)->i32 => 0
    linker
        .func_wrap("a", "m", |_a: i32, _b: i32, _c: i32, _d: i32| 0i32)
        .map_err(|e| e.to_string())?;
    // a.n: (i32,i32,i32)->i32 => 0
    linker.func_wrap("a", "n", |_a: i32, _b: i32, _c: i32| 0i32).map_err(|e| e.to_string())?;
    // a.o: (i32,i32)->i32 => -1
    linker.func_wrap("a", "o", |_a: i32, _b: i32| -1i32).map_err(|e| e.to_string())?;
    // a.p / a.q: (i32,i32,i32)->i32 => 0 / -1
    linker.func_wrap("a", "p", |_a: i32, _b: i32, _c: i32| 0i32).map_err(|e| e.to_string())?;
    linker.func_wrap("a", "q", |_a: i32, _b: i32, _c: i32| -1i32).map_err(|e| e.to_string())?;
    // a.r: (i32,i32)->i32 => 0
    linker.func_wrap("a", "r", |_a: i32, _b: i32| 0i32).map_err(|e| e.to_string())?;
    // a.s: (fd,low,high,whence,out)->i32  在 out 写入 0,0
    linker
        .func_wrap(
            "a",
            "s",
            |mut caller: wasmi::Caller<'_, TicketEnv>,
             _fd: i32,
             _low: i32,
             _high: i32,
             _whence: i32,
             out: i32|
             -> i32 {
                let m = caller.data().memory();
                let _ = m.write(&mut caller, out as usize, &0i32.to_le_bytes());
                let _ = m.write(&mut caller, (out + 4) as usize, &0i32.to_le_bytes());
                0
            },
        )
        .map_err(|e| e.to_string())?;
    // a.t: (dst,src,len)->i32  copyWithin
    linker
        .func_wrap(
            "a",
            "t",
            |mut caller: wasmi::Caller<'_, TicketEnv>, dst: i32, src: i32, len: i32| -> i32 {
                let m = caller.data().memory();
                let (d, s, l) = (dst as usize, src as usize, len.max(0) as usize);
                let buf = m.data(&caller).get(s..s + l).map(|x| x.to_vec());
                if let Some(buf) = buf {
                    let _ = m.write(&mut caller, d, &buf);
                }
                dst
            },
        )
        .map_err(|e| e.to_string())?;
    // a.u: (i32)->i32 => 0
    linker.func_wrap("a", "u", |_x: i32| 0i32).map_err(|e| e.to_string())?;
    // a.v: (fd,pbuf)->i32  u8[pbuf] = 4
    linker
        .func_wrap(
            "a",
            "v",
            |mut caller: wasmi::Caller<'_, TicketEnv>, _fd: i32, pbuf: i32| -> i32 {
                let _ = caller.data().memory().write(&mut caller, pbuf as usize, &[4u8]);
                0
            },
        )
        .map_err(|e| e.to_string())?;
    // a.w / a.x: (i32,i32)->i32
    linker.func_wrap("a", "w", |_a: i32, _b: i32| 0i32).map_err(|e| e.to_string())?;
    linker
        .func_wrap(
            "a",
            "x",
            |mut caller: wasmi::Caller<'_, TicketEnv>, cnt: i32, sz: i32| -> i32 {
                let m = caller.data().memory();
                let _ = m.write(&mut caller, cnt as usize, &0i32.to_le_bytes());
                let _ = m.write(&mut caller, sz as usize, &0i32.to_le_bytes());
                0
            },
        )
        .map_err(|e| e.to_string())?;
    // a.y: (i32,i32,i32)->i32 => 0
    linker.func_wrap("a", "y", |_a: i32, _b: i32, _c: i32| 0i32).map_err(|e| e.to_string())?;
    // a.z / a.A / a.B / a.C: ()->i32 => 0
    linker.func_wrap("a", "z", || 0i32).map_err(|e| e.to_string())?;
    linker.func_wrap("a", "A", || 0i32).map_err(|e| e.to_string())?;
    linker.func_wrap("a", "B", || 0i32).map_err(|e| e.to_string())?;
    linker.func_wrap("a", "C", || 0i32).map_err(|e| e.to_string())?;
    // a.D: (i32,i32,i32,i32)->i32 => 0
    linker
        .func_wrap("a", "D", |_a: i32, _b: i32, _c: i32, _d: i32| 0i32)
        .map_err(|e| e.to_string())?;
    // a.E / a.F: (i32,i32)->i32 => 0
    linker.func_wrap("a", "E", |_a: i32, _b: i32| 0i32).map_err(|e| e.to_string())?;
    linker.func_wrap("a", "F", |_a: i32, _b: i32| 0i32).map_err(|e| e.to_string())?;
    // a.G: ()->()
    linker.func_wrap("a", "G", || {}).map_err(|e| e.to_string())?;
    // a.H: (i32,i32,i32)->i32 => 0
    linker.func_wrap("a", "H", |_a: i32, _b: i32, _c: i32| 0i32).map_err(|e| e.to_string())?;
    // a.I: (i32,i32)->i32 => 0
    linker.func_wrap("a", "I", |_a: i32, _b: i32| 0i32).map_err(|e| e.to_string())?;
    // a.J..a.M: (i32)->i32 => 0
    linker.func_wrap("a", "J", |_x: i32| 0i32).map_err(|e| e.to_string())?;
    linker.func_wrap("a", "K", |_x: i32| 0i32).map_err(|e| e.to_string())?;
    linker.func_wrap("a", "L", |_x: i32| 0i32).map_err(|e| e.to_string())?;
    linker.func_wrap("a", "M", |_x: i32| 0i32).map_err(|e| e.to_string())?;
    // a.N: (i32,i32)->i32 => 0
    linker.func_wrap("a", "N", |_a: i32, _b: i32| 0i32).map_err(|e| e.to_string())?;
    // a.O: ()->i32 => 1
    linker.func_wrap("a", "O", || 1i32).map_err(|e| e.to_string())?;

    let instance = linker
        .instantiate(&mut store, &ctx.ticket)
        .and_then(|pre| pre.start(&mut store))
        .map_err(|e| e.to_string())?;

    let init = instance
        .get_typed_func::<(), ()>(&mut store, "P")
        .map_err(|e| e.to_string())?;
    init.call(&mut store, ()).map_err(|e| e.to_string())?;

    let alloc_func = instance
        .get_typed_func::<i32, i32>(&mut store, "R")
        .map_err(|e| e.to_string())?;

    let mut alloc = |s: &str| -> Result<i32, String> {
        let b = s.as_bytes();
        let p = alloc_func.call(&mut store, b.len() as i32 + 1).map_err(|e| e.to_string())?;
        let mut buf = b.to_vec();
        buf.push(0);
        store
            .data()
            .memory()
            .write(&mut store, p as usize, &buf)
            .map_err(|e| e.to_string())?;
        Ok(p)
    };

    let p1 = alloc(pid)?;
    let p2 = alloc(auth_ts)?;
    let p3 = alloc(cnlid)?;
    let p4 = alloc(guid)?;
    let p5 = alloc(YSPAPPID)?;
    let p6 = alloc(APP_VER)?;
    let out_len = pid.len() + auth_ts.len() + guid.len() + YSPAPPID.len() + 14;
    let out_ptr = alloc_func.call(&mut store, out_len as i32).map_err(|e| e.to_string())?;

    let build = instance
        .get_typed_func::<(i32, i32, i32, i32, i32, i32, i32), ()>(&mut store, "T")
        .map_err(|e| e.to_string())?;
    build
        .call(&mut store, (p1, p2, p3, p4, p5, p6, out_ptr))
        .map_err(|e| e.to_string())?;

    let mut out = vec![0u8; out_len];
    store
        .data()
        .memory()
        .read(&store, out_ptr as usize, &mut out)
        .map_err(|e| e.to_string())?;
    Ok(hex_lower(&out))
}

fn hex_lower(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len() * 2);
    for b in data {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

// ---------------------------------------------------------------------------
// cKey（AES-128-CBC）与签名工具，对齐 JS buildCKey / md5 拼接
// ---------------------------------------------------------------------------

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;

fn js_string_hash(s: &str) -> i32 {
    let mut hash: i32 = 0;
    for ch in s.encode_utf16() {
        hash = hash
            .wrapping_shl(5)
            .wrapping_sub(hash)
            .wrapping_add(ch as i32);
    }
    hash
}

pub fn build_ckey(cnlid: &str, ts: i64, guid: &str) -> Result<String, String> {
    let hash_source = [
        "", cnlid, &ts.to_string(), "mg3c3b04ba", APP_VER, guid, "5910204",
        "https://www.yangshipin.c", "mozilla/5.0 (macintosh; ", "", "Mozilla",
        "Netscape", "MacIntel", "",
    ]
    .join("|");
    let hash = js_string_hash(&hash_source);
    let plain = format!("|{hash}{hash_source}");

    let key = hex_to_bytes("48e5918a74ae21c972b90cce8af6c8be")?;
    let iv = hex_to_bytes("9a7e7d23610266b1d9fbf98581384d92")?;

    let enc = Aes128CbcEnc::new_from_slices(&key, &iv)
        .map_err(|e| e.to_string())?
        .encrypt_padded_vec::<Pkcs7>(plain.as_bytes());
    Ok(format!("--01{}", hex_upper(&enc)))
}

fn hex_to_bytes(s: &str) -> Result<Vec<u8>, String> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect()
}

fn hex_upper(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len() * 2);
    for b in data {
        s.push_str(&format!("{b:02X}"));
    }
    s
}

fn md5_hex(data: &str) -> String {
    let mut h = Md5::new();
    h.update(data.as_bytes());
    hex_lower(&h.finalize())
}

fn rand_str(n: usize) -> String {
    const CHARS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut rng = rand::thread_rng();
    (0..n)
        .map(|_| CHARS[rng.gen_range(0..CHARS.len())] as char)
        .collect()
}

fn base36(mut v: u64) -> String {
    const CHARS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if v == 0 {
        return "0".to_string();
    }
    let mut res = Vec::new();
    while v > 0 {
        res.push(CHARS[(v % 36) as usize] as char);
        v /= 36;
    }
    res.into_iter().rev().collect()
}

// ---------------------------------------------------------------------------
// 取流：resolveChannelLive 1:1 对齐
// ---------------------------------------------------------------------------

struct EngineHttpClient {
    inner: reqwest::Client,
}

impl EngineHttpClient {
    fn new() -> Result<Self, String> {
        let inner = reqwest::Client::builder()
            .user_agent(UA)
            .http1_only()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(EngineHttpClient { inner })
    }

    async fn get_text(&self, url: &str, headers: &[(&str, &str)]) -> Result<(u16, String, String), String> {
        let mut req = self.inner.get(url);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let data = resp.text().await.map_err(|e| e.to_string())?;
        Ok((status, ct, data))
    }

    async fn get_buffer(&self, url: &str, headers: &[(&str, &str)]) -> Result<(u16, String, Vec<u8>), String> {
        let mut req = self.inner.get(url);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let data = resp.bytes().await.map_err(|e| e.to_string())?.to_vec();
        Ok((status, ct, data))
    }

    async fn post_form(&self, url: &str, headers: &[(&str, &str)], body: String) -> Result<String, String> {
        let mut req = self
            .inner
            .post(url)
            .header("content-type", "application/x-www-form-urlencoded;charset=UTF-8")
            .body(body);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        resp.text().await.map_err(|e| e.to_string())
    }

    async fn post_json(&self, url: &str, headers: &[(&str, &str)], body: String) -> Result<String, String> {
        let mut req = self
            .inner
            .post(url)
            .header("content-type", "application/json;charset=UTF-8")
            .body(body);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        resp.text().await.map_err(|e| e.to_string())
    }
}

static PLAYLIST_CACHE: OnceLock<Mutex<HashMap<String, (String, Instant)>>> = OnceLock::new();

fn playlist_cache() -> &'static Mutex<HashMap<String, (String, Instant)>> {
    PLAYLIST_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

static HTTP: OnceLock<EngineHttpClient> = OnceLock::new();

fn http() -> &'static EngineHttpClient {
    HTTP.get_or_init(|| EngineHttpClient::new().expect("engine http client 初始化失败"))
}

fn json_path<'a>(v: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut cur = v;
    for p in path {
        cur = cur.get(*p)?;
    }
    Some(cur)
}

/// 对齐 JS resolveChannelLive。
pub async fn resolve_channel_live(app: &AppState, slug: &str) -> Result<Option<String>, String> {
    let canonical = crate::channels::canonical(slug);
    let Some(meta) = app.directory.get_meta(&canonical) else {
        return Ok(None);
    };

    let now = Instant::now();
    if let Some((pl, t)) = playlist_cache().lock().unwrap().get(&canonical) {
        if now.duration_since(*t).as_millis() < 30000 {
            return Ok(Some(pl.clone()));
        }
    }

    let client = http();
    let now_ms_v = now_ms() as u64;
    let guid = format!("{}_{}", base36(now_ms_v), rand_str(13));
    let cookie = format!(
        "guid={guid}; versionName=99.99.99; versionCode=999999; vplatform=109; platformVersion=Chrome; deviceModel=148; newLogin=1; pc_version=1.1.16"
    );

    // ---- 1. /v1/player/auth ----
    let rand_str_1 = rand_str(10);
    let auth_sorted = format!(
        "appid=ysp_pc&guid={guid}&pid={}&rand_str={rand_str_1}n@7QKk%YeSjfw%22",
        meta.pid
    );
    let auth_sign = md5_hex(&auth_sorted);
    let auth_payload = form_urlencoded::Serializer::new(String::new())
        .append_pair("pid", &meta.pid)
        .append_pair("guid", &guid)
        .append_pair("appid", "ysp_pc")
        .append_pair("rand_str", &rand_str_1)
        .append_pair("signature", &auth_sign)
        .finish();

    let auth_res = client
        .post_form(
            "https://player-api.yangshipin.cn/v1/player/auth",
            &[
                ("origin", "https://www.yangshipin.cn"),
                ("referer", "https://www.yangshipin.cn/"),
                ("user-agent", UA),
                ("cookie", &cookie),
                ("yspappid", YSPAPPID),
            ],
            auth_payload,
        )
        .await?;

    if std::env::var("YSP_ENGINE_DEBUG").is_ok() { eprintln!("[debug] auth_res: {}", &auth_res[..auth_res.len().min(600)]); }
    let auth_json: Value = serde_json::from_str(&auth_res).map_err(|e| format!("auth 解析失败: {e}"))?;
    let auth_token = json_path(&auth_json, &["data", "token"])
        .and_then(|v| v.as_str())
        .ok_or("auth failed")?
        .to_string();
    let auth_ts = json_path(&auth_json, &["data", "ts"])
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default();

    // ---- 2. openapi token（keygen 生成 rnd）----
    let ts_ms = now_ms_v.to_string();
    let mut kg1 = Keygen::new(&KeygenState {
        guid: guid.clone(),
        yspappid: YSPAPPID.to_string(),
        version: "v1".to_string(),
        host: "www.yangshipin.cn".to_string(),
        protocol: "https:".to_string(),
        token: String::new(),
        input: String::new(),
        ts: ts_ms.clone(),
    })?;
    let rnd = kg1.get_rnd()?;
    let token_url = format!(
        "https://h5access.yangshipin.cn/web/open/token?yspappid={YSPAPPID}&guid={guid}&vappid=59306155&vsecret=b42702bf7309a179d102f3d51b1add2fda0bc7ada64cb801&raw=1&version=v1&ts={ts_ms}&rnd={rnd}"
    );
    let (_st, _ct, token_data) = client
        .get_text(
            &token_url,
            &[("referer", "https://www.yangshipin.cn/"), ("user-agent", UA)],
        )
        .await?;
    if std::env::var("YSP_ENGINE_DEBUG").is_ok() { eprintln!("[debug] token_data: {}", &token_data[..token_data.len().min(600)]); }
    let token_json: Value = serde_json::from_str(&token_data).map_err(|e| format!("token 解析失败: {e}"))?;
    let openapi_token = json_path(&token_json, &["data", "token"])
        .and_then(|v| v.as_str())
        .ok_or("token missing")?
        .to_string();
    let openapi_ts = json_path(&token_json, &["data", "ts"])
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .unwrap_or_else(|| ts_ms.clone());

    // ---- 3. cKey + 签名体 ----
    let req_ts = (now_ms_v / 1000) as i64;
    let ckey = build_ckey(&meta.sid, req_ts, &guid)?;

    let live_sign_body: Vec<(&str, String)> = vec![
        ("adjust", "1".to_string()),
        ("appVer", APP_VER.to_string()),
        ("app_version", APP_VER.to_string()),
        ("cKey", ckey),
        ("channel", "ysp_tx".to_string()),
        ("cmd", "2".to_string()),
        ("cnlid", meta.sid.clone()),
        ("defn", meta.defn.clone()),
        ("devid", "devid".to_string()),
        ("dtype", "1".to_string()),
        ("encryptVer", "8.1".to_string()),
        ("guid", guid.clone()),
        ("livepid", meta.pid.clone()),
        ("otype", "ojson".to_string()),
        ("platform", "5910204".to_string()),
        ("sphttps", "1".to_string()),
        ("stream", "2".to_string()),
    ];

    // JS: keys 排序 a.toLowerCase().localeCompare(b.toLowerCase()) || a.localeCompare(b)
    // 该固定键集的实际顺序（与 Node 实测一致）：
    const SORTED_BODY_KEYS: [&str; 17] = [
        "adjust", "app_version", "appVer", "channel", "cKey", "cmd", "cnlid", "defn",
        "devid", "dtype", "encryptVer", "guid", "livepid", "otype", "platform", "sphttps", "stream",
    ];
    let get_val = |k: &str| -> String {
        live_sign_body
            .iter()
            .find(|(key, _)| *key == k)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    let sorted_pairs: Vec<String> = SORTED_BODY_KEYS
        .iter()
        .map(|k| format!("{k}={}", get_val(k)))
        .collect();
    let body_md5 = md5_hex(&sorted_pairs.join("&"));
    let req_id = format!("999999{}{}", rand_str(10), now_ms_v);
    let sdk_input = format!("{body_md5}-{guid}-1-{req_id}");

    // ---- 4. keygen 生成播放签名 + ticket 票据 ----
    let mut kg2 = Keygen::new(&KeygenState {
        guid: guid.clone(),
        yspappid: YSPAPPID.to_string(),
        version: "v1".to_string(),
        host: "www.yangshipin.cn".to_string(),
        protocol: "https:".to_string(),
        token: openapi_token,
        input: sdk_input.clone(),
        ts: openapi_ts,
    })?;
    let sign_hex = kg2.get_sign()?;
    let yspsdksign = format!("{sign_hex}-{sdk_input}");

    let ticket = build_ticket(&meta.pid, &auth_ts, &meta.sid, &guid)?;

    // ---- 5. /v1/player/get_live_info ----
    let rand_str_2 = rand_str(10);
    let mut final_body = serde_json::Map::new();
    for (k, v) in &live_sign_body {
        // JS 原版中 adjust 为数字 1，其余均为字符串
        let val = if *k == "adjust" {
            Value::Number(serde_json::Number::from(1))
        } else {
            Value::String(v.clone())
        };
        final_body.insert((*k).to_string(), val);
    }
    final_body.insert("rand_str".to_string(), Value::String(rand_str_2.clone()));

    // JS: Object.keys(finalBody).sort()（默认字节序排序）+ 盐
    let mut final_keys: Vec<&str> = final_body.keys().map(|s| s.as_str()).collect();
    final_keys.sort_unstable();
    let final_sorted: Vec<String> = final_keys
        .iter()
        .map(|k| {
            let v = final_body.get(*k).cloned().unwrap_or(Value::Null);
            match v {
                Value::String(s) => format!("{k}={s}"),
                other => format!("{k}={other}"),
            }
        })
        .collect();
    let final_sign = md5_hex(&format!("{}0f$IVHi9Qno?G", final_sorted.join("&")));
    final_body.insert("signature".to_string(), Value::String(final_sign));

    let json_payload = Value::Object(final_body).to_string();
    if std::env::var("YSP_ENGINE_DEBUG").is_ok() { eprintln!("[debug] payload: {json_payload}"); eprintln!("[debug] yspsdksign: {yspsdksign}"); eprintln!("[debug] body_md5: {body_md5} req_id: {req_id}"); eprintln!("[debug] ticket: {ticket}"); }

    let live_res = client
        .post_json(
            "https://player-api.yangshipin.cn/v1/player/get_live_info",
            &[
                ("origin", "https://www.yangshipin.cn"),
                ("referer", "https://www.yangshipin.cn/"),
                ("user-agent", UA),
                ("cookie", &cookie),
                ("yspappid", YSPAPPID),
                ("yspsdkinput", &body_md5),
                ("yspsdksign", &yspsdksign),
                ("seqId", "1"),
                ("request-id", &req_id),
                ("yspPlayerToken", &auth_token),
                ("yspticket", &ticket),
            ],
            json_payload,
        )
        .await?;

    if std::env::var("YSP_ENGINE_DEBUG").is_ok() { eprintln!("[debug] live_res: {}", &live_res[..live_res.len().min(1200)]); }
    let live_json: Value = serde_json::from_str(&live_res).map_err(|e| format!("live_info 解析失败: {e}"))?;
    let mut playurl = json_path(&live_json, &["data", "playurl"])
        .and_then(|v| v.as_str())
        .ok_or("missing playurl")?
        .to_string();
    if let Some(ext) = json_path(&live_json, &["data", "extended_param"]).and_then(|v| v.as_str()) {
        playurl.push_str(ext);
    }

    // ---- 6. 拉取上游 m3u8 并重写分片地址 ----
    let (st, _ct, m3u8_data) = client
        .get_text(&playurl, &[("user-agent", UA), ("referer", "https://www.yangshipin.cn/")])
        .await?;
    if st != 200 || !m3u8_data.contains("#EXTM3U") {
        return Err("invalid upstream m3u8".to_string());
    }

    let base = url::Url::parse(&playurl).map_err(|e| e.to_string())?;
    let port = app.engine_port;
    let mut out_lines = Vec::new();
    for line in m3u8_data.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('#') {
            out_lines.push(trimmed.to_string());
        } else {
            let full_seg_url = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                trimmed.to_string()
            } else {
                base.join(trimmed).map_err(|e| e.to_string())?.to_string()
            };
            let enc = form_urlencoded::byte_serialize(full_seg_url.as_bytes()).collect::<String>();
            out_lines.push(format!("http://127.0.0.1:{port}/segment?url={enc}"));
        }
    }

    let final_playlist = format!("{}\n", out_lines.join("\n"));
    playlist_cache()
        .lock()
        .unwrap()
        .insert(canonical, (final_playlist.clone(), Instant::now()));
    Ok(Some(final_playlist))
}

// ---------------------------------------------------------------------------
// HTTP 服务（axum）：/health /all.m3u /segment /live/{slug}.m3u8 /replay-segment.ts
// ---------------------------------------------------------------------------

fn gateway_port() -> i32 {
    std::env::var("YSP_GATEWAY_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn catchup_channels() -> &'static std::collections::HashSet<String> {
    static S: OnceLock<std::collections::HashSet<String>> = OnceLock::new();
    S.get_or_init(|| {
        std::env::var("YSP_CATCHUP_CHANNELS")
            .unwrap_or_default()
            .split(',')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect()
    })
}

fn is_time_window_query(query: &str) -> bool {
    query
        .split('&')
        .filter_map(|p| p.split('=').next())
        .any(|k| TIME_WINDOW_PARAMS.contains(&k.to_lowercase().as_str()))
}

pub async fn serve(app: std::sync::Arc<AppState>, shutdown: tokio::sync::watch::Receiver<bool>) -> Result<(), String> {
    let router = axum::Router::new()
        .route("/health", axum::routing::get(engine_health))
        .route("/all.m3u", axum::routing::get(engine_all_m3u))
        .route("/segment", axum::routing::get(engine_segment))
        .route("/replay-segment.ts", axum::routing::get(engine_replay))
        .fallback(engine_dispatch)
        .with_state(app.clone());

    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], app.engine_port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("引擎端口 {addr} 绑定失败: {e}"))?;

    // 预编译 WASM 模块，避免首个请求承担编译开销
    let _ = tokio::task::spawn_blocking(engine_ctx).await;

    axum::serve(listener, router)
        .with_graceful_shutdown(wait_shutdown(shutdown))
        .await
        .map_err(|e| e.to_string())
}

async fn wait_shutdown(mut rx: tokio::sync::watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            break;
        }
    }
}

async fn engine_health() -> axum::response::Response {
    use axum::response::IntoResponse;
    let body = serde_json::to_string(&json!({
        "status": "ok",
        "version": ENGINE_VERSION,
        "engine": "ysp-engine"
    }))
    .unwrap_or_else(|_| r#"{"status":"ok"}"#.to_string());
    (
        [(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")],
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

async fn engine_all_m3u(
    axum::extract::State(app): axum::extract::State<std::sync::Arc<AppState>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let gw = gateway_port();
    let catchup = catchup_channels();
    let mut m3u = vec!["#EXTM3U".to_string()];
    for meta in app.directory.unique_channels() {
        let replay = if gw > 0 && catchup.contains(&meta.slug) {
            r#" catchup="append" catchup-days="7" catchup-source="?playseek=${(b)yyyyMMddHHmmss}-${(e)yyyyMMddHHmmss}""#
                .to_string()
        } else {
            String::new()
        };
        m3u.push(format!(
            "#EXTINF:-1 tvg-id=\"{}\" tvg-name=\"{}\" group-title=\"央视频\"{},{}",
            meta.slug, meta.name, replay, meta.name
        ));
        m3u.push(format!("http://127.0.0.1:{}/live/{}.m3u8", app.engine_port, meta.slug));
    }
    let body = format!("{}\n", m3u.join("\n"));
    (
        [(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")],
        [(axum::http::header::CONTENT_TYPE, "application/vnd.apple.mpegurl; charset=utf-8")],
        body,
    )
        .into_response()
}

async fn engine_segment(
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let target = query
        .and_then(|q| {
            form_urlencoded::parse(q.as_bytes())
                .find(|(k, _)| k == "url")
                .map(|(_, v)| v.into_owned())
        });
    let Some(target) = target else {
        return (axum::http::StatusCode::BAD_REQUEST, "missing url\n").into_response();
    };
    let Ok(parsed) = url::Url::parse(&target) else {
        return (axum::http::StatusCode::BAD_REQUEST, "invalid url\n").into_response();
    };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return (axum::http::StatusCode::FORBIDDEN, "forbidden segment url\n").into_response();
    }
    let host = parsed.host_str().unwrap_or("").to_lowercase();
    let allowed = crate::channels_data::ALLOWED_ENGINE_PROXY_SUFFIXES;
    let ok = allowed
        .iter()
        .any(|s| host == s[1..] || host.ends_with(s));
    if !ok {
        return (axum::http::StatusCode::FORBIDDEN, "forbidden segment url\n").into_response();
    }

    let client = http();
    match client
        .get_buffer(
            &target,
            &[("user-agent", UA), ("referer", "https://www.yangshipin.cn/")],
        )
        .await
    {
        Ok((status, ct, buf)) => {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_str(&if ct.is_empty() {
                    "video/mp2t".to_string()
                } else {
                    ct
                })
                .unwrap_or(axum::http::HeaderValue::from_static("video/mp2t")),
            );
            headers.insert(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, axum::http::HeaderValue::from_static("*"));
            (
                axum::http::StatusCode::from_u16(status).unwrap_or(axum::http::StatusCode::OK),
                headers,
                buf,
            )
                .into_response()
        }
        Err(e) => (
            axum::http::StatusCode::BAD_GATEWAY,
            format!("segment error: {e}\n"),
        )
            .into_response(),
    }
}

async fn engine_replay(
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    let path = "/replay-segment.ts";
    proxy_to_gateway(path, query.as_deref(), &headers, true).await
}

async fn engine_dispatch(
    axum::extract::State(app): axum::extract::State<std::sync::Arc<AppState>>,
    req: axum::http::Request<axum::body::Body>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(|s| s.to_string());

    // /live/{slug}.m3u8 或 /{slug}.m3u8
    let slug = if let Some(rest) = path.strip_prefix("/live/") {
        rest.strip_suffix(".m3u8")
    } else {
        path.strip_suffix(".m3u8")
    };
    let Some(slug) = slug else {
        return (axum::http::StatusCode::NOT_FOUND, "not found\n").into_response();
    };
    let valid = slug
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !valid || slug.is_empty() {
        return (axum::http::StatusCode::NOT_FOUND, "not found\n").into_response();
    }

    // 回看请求（带时间窗参数）转 Python 网关
    let q = query.as_deref().unwrap_or("");
    if is_time_window_query(q) {
        return proxy_to_gateway(&format!("/{slug}.m3u8"), Some(q), req.headers(), false).await;
    }

    match resolve_channel_live(&app, slug).await {
        Ok(Some(pl)) => (
            axum::http::StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
            pl,
        )
            .into_response(),
        Ok(None) => (axum::http::StatusCode::NOT_FOUND, "unknown channel\n").into_response(),
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("resolve error: {e}\n"),
        )
            .into_response(),
    }
}

async fn proxy_to_gateway(
    path: &str,
    query: Option<&str>,
    req_headers: &axum::http::HeaderMap,
    forward_range: bool,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let gw = gateway_port();
    if !(1..=65535).contains(&gw) {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            [(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "回看需要运行 Python 网关\n",
        )
            .into_response();
    }
    let target = match query {
        Some(q) if !q.is_empty() => format!("http://127.0.0.1:{gw}{path}?{q}"),
        _ => format!("http://127.0.0.1:{gw}{path}"),
    };

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(40))
        .build()
        .unwrap_or_default();
    let mut req = client.request(reqwest::Method::GET, &target);
    if forward_range {
        if let Some(range) = req_headers.get(axum::http::header::RANGE) {
            if let Ok(v) = range.to_str() {
                req = req.header("Range", v);
            }
        }
    }
    match req.send().await {
        Ok(upstream) => {
            let status = upstream.status();
            let mut headers = axum::http::HeaderMap::new();
            let ct = upstream
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("text/plain; charset=utf-8")
                .to_string();
            headers.insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_str(&ct)
                    .unwrap_or(axum::http::HeaderValue::from_static("text/plain; charset=utf-8")),
            );
            for key in ["x-ysp-source", "content-length", "content-range", "accept-ranges", "retry-after"] {
                if let Some(v) = upstream.headers().get(key) {
                    if let (Ok(k), Ok(v)) = (
                        axum::http::HeaderName::from_bytes(key.as_bytes()),
                        axum::http::HeaderValue::to_str(v),
                    ) {
                        headers.insert(k, axum::http::HeaderValue::from_str(v).unwrap_or_else(|_| v.parse().unwrap_or(axum::http::HeaderValue::from_static(""))));
                    }
                }
            }
            (
                axum::http::StatusCode::from_u16(status.as_u16()).unwrap_or(axum::http::StatusCode::OK),
                headers,
                axum::body::Body::from_stream(upstream.bytes_stream()),
            )
                .into_response()
        }
        Err(_) => (
            axum::http::StatusCode::BAD_GATEWAY,
            [(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "回看网关连接失败\n",
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// 单元测试：对齐 Node 原版输出
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// 非 0 时 `now_ms()` 返回该值，用于让 ticket 输出可复现（仅测试）。
    pub(super) static FIXED_NOW_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// 黄金输出：一组固定输入下 keygen / ticket 的全部输出，与 `tests/golden_wasm.txt` 逐字节比对。
    /// 该文件由原 wasmtime 实现生成；换 WASM 运行时（现为 wasmi）必须与之完全一致。
    /// 设置 YSPL_GOLDEN_OUT=路径 可改为把当前输出写到文件（用于重新生成）。
    #[test]
    fn golden_wasm_outputs() {
        FIXED_NOW_MS.store(1_733_808_000_123, std::sync::atomic::Ordering::SeqCst);
        let mut out = String::new();
        for (i, (guid, token, input, ts)) in [
            ("testguid123456", "", "", "1733808000000"),
            ("testguid123456", "faketoken", "abcd1234-testguid123456-1-999999abcdefghij1733808000000", "1733808000000"),
            ("mg3c3b04ba-xyz", "tok-中文-\u{1F600}", "in|put/with+chars==", "1700000000999"),
            ("", "t", "", "0"),
        ]
        .iter()
        .enumerate()
        {
            let st = KeygenState {
                guid: guid.to_string(),
                yspappid: "519748109".into(),
                version: "v1".into(),
                host: "www.yangshipin.cn".into(),
                protocol: "https:".into(),
                token: token.to_string(),
                input: input.to_string(),
                ts: ts.to_string(),
            };
            let mut kg = Keygen::new(&st).unwrap();
            out.push_str(&format!("keygen{i}.rnd={}\n", kg.get_rnd().unwrap()));
            out.push_str(&format!("keygen{i}.sign={}\n", kg.get_sign().unwrap()));
            // 同一实例重复调用（验证 free / 栈指针处理）
            out.push_str(&format!("keygen{i}.sign2={}\n", kg.get_sign().unwrap()));
        }
        for (i, (pid, ats, cnl, guid)) in [
            ("600001859", "1733808000", "2024078201", "testguid123456"),
            ("600001859", "1733808000", "2024078201", ""),
            ("1", "2", "3", "mg3c3b04ba-xyz"),
        ]
        .iter()
        .enumerate()
        {
            out.push_str(&format!("ticket{i}={}\n", build_ticket(pid, ats, cnl, guid).unwrap()));
        }
        out.push_str(&format!("ckey={}\n", build_ckey("2024078201", 1733808000, "testguid123456").unwrap()));
        if let Ok(path) = std::env::var("YSPL_GOLDEN_OUT") {
            std::fs::write(path, &out).unwrap();
        }
        assert_eq!(out, include_str!("../tests/golden_wasm.txt"));
    }


    #[test]
    fn test_js_string_hash() {
        let hash_source = [
            "", "2024078201", "1733808000", "mg3c3b04ba", "V1.0.0", "abc", "5910204",
            "https://www.yangshipin.c", "mozilla/5.0 (macintosh; ", "", "Mozilla",
            "Netscape", "MacIntel", "",
        ]
        .join("|");
        assert_eq!(js_string_hash(&hash_source), 1952238222);
    }

    #[test]
    fn test_base36() {
        assert_eq!(base36(0), "0");
        assert_eq!(base36(35), "z");
        assert_eq!(base36(36), "10");
    }

    #[test]
    fn test_keygen_rnd_sign() {
        let mut kg = Keygen::new(&KeygenState {
            guid: "testguid123456".to_string(),
            yspappid: "519748109".to_string(),
            version: "v1".to_string(),
            host: "www.yangshipin.cn".to_string(),
            protocol: "https:".to_string(),
            token: String::new(),
            input: String::new(),
            ts: "1733808000000".to_string(),
        })
        .unwrap();
        let rnd = kg.get_rnd().unwrap();
        assert!(!rnd.is_empty(), "rnd 为空");
        assert!(rnd.chars().all(|c| c.is_ascii_hexdigit()), "rnd 非十六进制: {rnd}");

        let mut kg2 = Keygen::new(&KeygenState {
            guid: "testguid123456".to_string(),
            yspappid: "519748109".to_string(),
            version: "v1".to_string(),
            host: "www.yangshipin.cn".to_string(),
            protocol: "https:".to_string(),
            token: "faketoken".to_string(),
            input: "abcd1234-testguid123456-1-999999abcdefghij1733808000000".to_string(),
            ts: "1733808000000".to_string(),
        })
        .unwrap();
        let sign = kg2.get_sign().unwrap();
        assert!(!sign.is_empty(), "sign 为空");
        assert!(sign.chars().all(|c| c.is_ascii_hexdigit()), "sign 非十六进制: {sign}");
    }

    #[test]
    fn test_build_ticket() {
        let t = build_ticket("600001859", "1733808000", "2024078201", "testguid123456").unwrap();
        assert!(!t.is_empty(), "ticket 为空");
        assert!(t.chars().all(|c| c.is_ascii_hexdigit()), "ticket 非十六进制: {t}");
    }

    #[test]
    fn test_ckey() {
        let c = build_ckey("2024078201", 1733808000, "testguid123456").unwrap();
        assert!(c.starts_with("--01"), "cKey 前缀错误: {c}");
        assert!(c.len() > 6 && c[4..].chars().all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit()));
    }
}
