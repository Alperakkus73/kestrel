---
tags: [home, ops, contract, ai-bootstrap]
updated: 2026-12-26
---

# AI Session Bootstrap — Her Oturumda İLK Okunacak Protokol

> **Amaç:** Yeni bir oturum veya `/swarm` işçisi başladığında tüm 68K satırlık depoyu baştan taramak yerine **60 saniyede** tam mimari bağlama oturmak, kritik sözleşmeleri asla bozmamak ve değişiklik sonrası beyni güncel tutmak.

---

## Adım 1: Göreve Göre Yalnızca İlgili Bağlamı Yükle (Context Budget)

Her oturumda mutlaka oku:
1. [[Current-State-Dashboard]] (son commit, test sayıları, aktif faz)
2. Aşağıdaki tabloda görevine karşılık gelen **2–4 not**:

| Çalışılacak Alan | Okunacak Notlar |
| :--- | :--- |
| **Kendi JS Motorumuz (`kestrel-js`)** | [[kestrel-js]], [[MOC-Kestrel-JS]], [[JS-Engine-Architecture-Spec]], [[JS-Test262-Milestones]], [[ADR-005-Custom-Rust-JS-Engine-Over-Boa]], [[kestrel-engine]] |
| **Android UI / WebView / RAM** | [[Android-Hybrid-Shell]], [[JNI-23-Symbol-Contract]], [[Memory-Budget-And-Idle-RAM-Diet]], [[YouTube-Reddit-Compatibility-Checklist]] |
| **Rust JNI Köprüsü (`kestrel-android`)** | [[kestrel-android]], [[JNI-23-Symbol-Contract]], [[Memory-Budget-And-Idle-RAM-Diet]] |
| **Ağ, AdBlock & Kozmetik Filtre** | [[kestrel-net]], [[YouTube-Reddit-Compatibility-Checklist]], [[Hybrid-Dual-Engine-Architecture]] |
| **HTML/CSS/Layout/Render** | [[kestrel-engine]], [[kestrel-render]], [[ADR-002-64B-Arena-DOM-Over-Rc-RefCell]] |
| **Küresel Arama & Crawler** | [[Global-Search-Pipeline]], [[kestrel-search-core]], [[kestrel-crawler]], [[ADR-004-Independent-Sharded-Search-With-Global-Fallback]] |

---

## Adım 2: ASLA Bozma — 7 Demir Kural (Hard Invariants)

1. **Saf-Rust Zero-C++ Kuralı ([[ADR-001-Pure-Rust-Zero-Cpp-Stack]]):** `openssl-sys`, `aws-lc-sys`, `rocksdb`, `skia`, `fontconfig-sys` gibi C/C++ sistem bağımlılıkları ekleme! Android `.so` kütüphanesi yalnızca `[libdl.so, libm.so, libc.so]` linklemeli ve `0x4000` (16 KB) ELF sayfa hizalamasını korumalıdır.
2. **Boşta Sıfır Ağırlık Kuralı ([[Memory-Budget-And-Idle-RAM-Diet]]):**
   - `MainActivity.onCreate` sırasında **0 WebView, 0 Bitmap, 0 DirectByteBuffer**.
   - `HybridBrowserSession::new` sırasında **0 Tokio thread, 0 `reqwest`, 0 `KestrelRenderer`, 0 `FontEngine`, 0 `Boa`/`kestrel-js`**. Boşta Rust çekirdeği **< 100 KiB** kalmalıdır (`69.04 KiB` mevcut).
3. **Sıcak Yol (Hot Path) Kilitsizlik Kuralı ([[JNI-23-Symbol-Contract]]):** `nativeShouldBlockRequest` ve `nativeGetCosmeticCss`, Android WebView IO iş parçacıklarından eşzamanlı çağrılır. Asla `LiteRuntime` mutex'ini kilitleme; `Arc<AdBlockEngine>` / `Arc<CosmeticFilterEngine>` üzerinden kilitsiz/`RwLock`-read ve **< 500 ns** çalış.
4. **JNI 23-Sembol Birebir Eşleşme ([[JNI-23-Symbol-Contract]]):** `KestrelEngine.kt` içinde bir `external fun` veya `KestrelModels.kt` içinde bir JSON anahtarı değişirse aynı turda `crates/kestrel-android/src/jni_bridge.rs` güncellenmeli ve `javap -s -p` ↔ `llvm-nm -D` doğrulaması yapılmalıdır.
5. **YouTube & Reddit Sıfır Kırılma ([[YouTube-Reddit-Compatibility-Checklist]]):** `googlevideo.com`, `ytimg.com`, `youtubei/v1/player`, `v.redd.it`, `i.redd.it`, `redditstatic.com` asla bloklanmamalı; kozmetik CSS asla `<video>`, `<main>`, `<article>`, `<nav>` gizlememelidir.
6. **Sıfır Uyarı Kapısı:** Her değişiklik sonrası:
   - `cargo test --workspace` (100% PASS)
   - `cargo clippy --workspace --all-targets -- -D warnings` (0 uyarı)
   - Android değiştiyse: `gradle :app:compileDebugKotlin --rerun-tasks --no-daemon` + `./android/build_android.sh`
7. **Beyni Güncelle & Doğrula:** Her mimari değişiklik veya yeni crate sonrasında ilgili vault notunu, [[Current-State-Dashboard]] ve [[Benchmark-History-Log]] dosyalarını güncelle; `python3 scripts/verify_vault.py` çalıştırarak **0 kırık `[[wikilink]]`** olduğunu doğrula ve `Alperakkus73/kestrel` deposuna push'la.

---

## Adım 3: Yeni Görev / Swarm İşçi Açarken Kural

- Her işçiye kendi crate dizini + ilgili Obsidian not yolu verilir (`vault/02-Crates/<crate>.md`).
- Yeni mimari karar alınırsa [[ADR-Template]] kullanılarak `04-ADRs/ADR-NNN-*.md` eklenir.
- Oturum bitişinde [[Session-Handoff-Template]] düzeninde [[Session-Log-2026-12]] altına kısa bir kayıt düşülür.
