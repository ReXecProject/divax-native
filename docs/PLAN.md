# DivaX Native — Uygulama Planı

**Hedef oyun:** Hatsune Miku: Project DIVA X — PS Vita, EU (`PCSB01007`)
**Hedef platformlar:** macOS (Apple Silicon, `aarch64-apple-darwin`) · Windows (`x86_64-pc-windows-msvc`) · Linux (`x86_64-unknown-linux-gnu`)
**Dil:** %100 Rust (yeniden derlenen oyun kodu dahil — C üretimi yok)
**GUI:** Slint
**Grafik:** Vulkan 1.4 · macOS'te KosmicKrisp ICD (Metal 4) · Windows/Linux'ta yerel Vulkan
**Hedef:** 60 fps, sistem çözünürlüğüne göre otomatik ölçeklenen render çözünürlüğü

Bu belge onaylanan plandır. Her kilometre taşı çalışır bir çıktı bırakır.

**Durum:** M0 tamamlandı (workspace, `divax-core`, Slint kabuğu, CLI, CI). M1 tamamlandı
(`divax-container`: PKG + PFS + SFO + RIF, gerçek paketle doğrulandı). M2 tamamlandı: SELF→ELF
çözücü, `divax-loader` (ELF/PRX, SCE modül bilgisi, NID) ve `divax-analyze` (fonksiyon keşfi) gerçek
`eboot.bin`/`eboot.elf` ve sistem modülleri üzerinde doğrulandı (bkz. 3.6). **M3 sürüyor**
(bkz. 3.7): `divax-rt` (konuk bellek + CPU) ve `divax-codegen` (IR, çift yollu semantik, Rust
emisyonu) hazır. Hem 16-bit Thumb hem 32-bit Thumb-2 **tamsayı** komut seti bit-bit doğrulandı:
gerçek oyunun **1.493.640 komutluk kodundan 110'u hariç hepsi (%99,99)** Rust'a çevriliyor
(tamsayı + skaler VFP + NEON + LDREX/STREX; oyunda ARM modu kod yok); Capstone ile çelişki **0**,
komut boyu uyuşmazlığı 0. Kalan: 74 `bkpt` (trap doğru davranış), 11 `MLS`/`SXTAH`/`UXTAH` ve
veri olan birkaç sözcük.

---

## 1. Mevcut durum ve referanslar

| Kaynak | Ne veriyor | Nasıl kullanılacak |
|---|---|---|
| `Vita3K/` | PKG/PFS/SELF işleme, NID tabloları, libgxm/SceFios2/SceLibc'nin gözlenen davranışı | Davranış referansı; kod kopyalanmaz (GPL uyumu için yalnızca okunur, kendi Rust implementasyonumuz yazılır) |
| `nativ/` | Statik recompilation hattının iskeleti (`analyze → recomp → build → run`), runtime'ın syscall yüzeyi, USSE→SPIR-V shader yolu | Mimari referans; hattımız Rust ve farklı bir kod üretici ile sıfırdan yazılır |
| `EP0177-…PCSB01007….pkg` | Test için gerçek oyun paketi (2.5 GB) | Yalnızca yerel doğrulama; repoya asla girmez |
| `work.bin` | Paketin licence (RIF) dosyası | Yerel doğrulama; repoya girmez |
| KosmicKrisp (Mesa) | Vulkan 1.4 uyumlu Vulkan→Metal 4 sürücüsü, macOS 26+, M1–M5 | macOS grafik yolu; `VK_DRIVER_FILES` ile seçilir |

Makinede doğrulanan ortam: macOS 27.2, `arm64`, `cargo/rustc 1.99.1`, Homebrew mevcut.
macOS 27 ≥ 26 olduğu için KosmicKrisp yolu bu makinede kullanılabilir.

**Lisans:** Hem Vita3K hem Nativ GPL-2.0+ olduğundan proje **GPL-2.0-or-later** olacak. Sony kodu,
oyun kodu, firmware veya anahtar tablosu repoda bulunmayacak; şifreleme anahtarları yalnızca
kullanıcının kendi dosyalarından, bellekte türetilecek.

---

## 2. Mimari kararlar

### 2.1 Üretilen kod: C değil, Rust

Nativ C üretir. Biz **Rust** üreteceğiz: her guest fonksiyonu için bir `unsafe fn`, `Cpu` register
file'ı üzerinde çalışan, `staticlib` olarak derlenip runtime'a doğrudan linklenen bir crate.
Kazanç: tek araç zinciri (rustc), FFI sınırı yok, `#[inline]`/LTO ile register file'ın önemli kısmı
register'lara taşınabilir. Maliyet: rustc, aynı hacimdeki C'den yavaş derler (bkz. Risk R3).

### 2.2 Misafir belleği

4 GiB tek blok rezervasyon; guest adresi = taban + offset. Üretilen kod tek bir `*mut u8` taban
üzerinden indeksler; çeviri tablosu yok. 32-bit pointer semantiği bozulmaz.

### 2.3 libgxm stratejisi — KARAR: (B) host-side GXM (2 Aralık 2026)

İki yol var:

- **(A) Firmware'dan yeniden derleme** (Nativ'in yolu): Sony'nin libgxm'i kullanıcının firmware'ından
  ARM→Rust çevrilip çalıştırılır. Maksimum doğruluk, ama kullanıcıdan PUP firmware ve ek çözme
  hattı ister; elimizde şu an PUP yok.
- **(B) Host-side GXM implementasyonu** (Vita3K'nın yolu, önerilen): GXM API'si Rust'ta yeniden
  yazılır; state okunur, API-nötr draw stream üretilir, Vulkan'a gider. Firmware bağımlılığı yok,
  hata ayıklama çok daha kolay, shader hattı bizim kontrolümüzde.

**Öneri: (B).** Pack yapısı (A) desteklenebilecek şekilde tasarlanır (`pack.toml` içinde modül
kaynağı `host` | `firmware`), böylece ileride firmware yolu eklenebilir. Bu karar M5'i doğrudan
belirliyor, o yüzden onay istiyorum.

### 2.4 Grafik: tek API, üç platform

Tüm platformlarda Vulkan 1.4 (`ash`). macOS'te:
1. `components/kosmickrisp/libkosmickrisp_icd.dylib` + ICD JSON manifest (indirilir, SHA-256 doğrulanır),
2. `VK_DRIVER_FILES` ve `VK_ICD_FILENAMES` bu manifeste ayarlanır,
3. `vkCreateInstance` → Metal 4 arkasında çalışır.

Windows/Linux'ta sistem Vulkan loader + sürücü kullanılır; macOS'te loader da component olarak
gelir (Vulkan SDK'dan yalnızca loader + KosmicKrisp, SDK'nın tamamı değil).

### 2.5 Frame pacing

Oyun içi mantık 30 Hz'e kilitli olabilir (Vita hedefi), ama render/display 60 Hz'de sunulacak:
display timer, ses saati ve frame limiter **aynı monotonik saatten** beslenir; ara kareler
tekrarlanır veya interpolasyon gerektirmeyen sahne için doğrudan 60'ta çizilir. Hedef: kare süresi
16.67 ms altında, %1 low 20 ms altında.

### 2.6 Çözünürlük: sistemden türetilen otomatik ölçek

`Auto` modunda:
```
usable = görüntülenebilir alan (menü çubuğu + dock hariç), HiDPI piksel cinsinden
scale  = max { s ∈ 1..=6 : 960*s ≤ usable.w ve 544*s ≤ usable.h }
scale  = min(scale, Metal önerilen çalışma seti sınırına göre kalan VRAM ile hesaplanan üst sınır)
```
Sonra çalışma zamanında dinamik çözünürlük: son 60 karenin %95 frame-time'ı 16.67 ms'i aşarsa ölçek
bir kademe düşer, 5 saniye rahat çalışma sonrası bir kademe yükselir (histerezis ile titremesiz).
Manuel 1×–6× seçimi de var; `Auto` varsayılan.

### 2.7 Bileşen indirici

İlk açılışta indirilecek bileşenler (platform bazlı manifest, JSON):
sabitlenmiş Rust toolchain (yoksa), macOS'te KosmicKrisp ICD + Vulkan loader, shader derleme
araçları. Her bileşen: URL, boyut, SHA-256, sürüm, çıkarma biçimi (tar.zst / zip). İndirme
sürdürülebilir (HTTP Range), yarıda kalan dosya `.part` olarak kalır, doğrulanmadan aktive edilmez.
Ağ yoksa uygulama açılır ama recompile/oyna devre dışı, açıklayıcı mesajla.

### 2.8 Save yedekleme biçimi

`backups/PCSB01007/<YYYYMMDDTHHMMSSZ>.dvxsave` = zip:
```
manifest.json   { title, version, created_at, app_version, files: [{path, size, sha256}], archive_sha256 }
save/...        oyunun kayıt ağacı
```
Geri yükleme: geçici dizine aç → her dosyanın hash'ini doğrula → mevcut kaydı `pre-restore`
snapshot'ı olarak al → atomik olarak yer değiştir. Bozuk/eksik arşiv **uygulanmaz**.

---

## 3. Crate haritası

```
divax/
  Cargo.toml                 workspace (resolver 3)
  crates/
    divax-core               tipler, ayarlar (TOML), hata modeli, yollar, olaylar
    divax-container          PKG, PFS, SELF→ELF, SFO, RIF  (saf Rust, sıfır kopya okuma)
    divax-loader             ELF/PRX yükleme, SCE module info, NID import/export çözümü
    divax-analyze            fonksiyon keşfi: export, call, code pointer, jump table, prologue
    divax-codegen            ARMv7 · Thumb-2 · VFP · NEON → Rust; golden test üreteci
    divax-rt                 guest bellek, Cpu, kernel nesneleri, thread, dosya, savedata
    divax-gfx                GXM state → draw stream, USSE → SPIR-V, render target view'ları
    divax-gfx-vk             Vulkan backend (ash), KosmicKrisp seçimi, swapchain, pacing
    divax-audio              NGS motoru, ATRAC9 çözme
    divax-input              gamepad/keyboard → Vita tuşları, dokunmatik panel eşlemesi
    divax-net                bileşen indirici (resume + SHA-256)
    divax-pipeline           aşama orkestrasyonu, ilerleme olayları, pack üretimi
    divax-ui                 Slint arayüzü
    divax-cli                headless: verify/decrypt/analyze/build/run/e2e
  packs/PCSB01007/           pack.toml, hooks.rs, shaders.txt
  assets/                    ikonlar, banner
  docs/                      PLAN.md, architecture.md, nid-notlari.md
```

Kurallar: `divax-core` dışında crate'ler birbirine doğrudan bağımlı olmaz (olay/trait üzerinden);
platforma özel hiçbir API `divax-platform-vk`/`platform` dışına sızmaz; `divax-ui` yalnızca
`divax-pipeline` olaylarını dinler, iş mantığı içermez.

---

## 3.5 M1 doğrulama sonuçları (gerçek paket)

`PCSB01007` EU paketiyle ölçülenler — hiçbiri repoya girmeyen, yalnızca yerel doğrulama:

| Ölçüm | Değer |
|---|---|
| Paket kimliği | app, `PCSB01007`, v1.00, "Hatsune Miku: Project DIVA X" |
| Paket anahtarı revizyonu | 2 |
| Paket boyutu / toplam | 2.661.067.760 bayt, başlığın dediği 2.661.067.760 |
| PKG girdisi | 132 dosya, 16 klasör, 2.661.052.784 bayt |
| PKG doğrulama süresi | 12–18 s (release, tek çekirdek) |
| PFS | `files.db` sürüm 5, image_spec 1, kök sayfa 13, 50+ düğüm |
| PFS çözme | 125 şifreli + 2 şifresiz üye, 14 klasör, 2.659.115.699 bayt, tüm sektör ICV'leri geçti (78 s) |
| `eboot.bin` | 3.127.104 bayt, SELF v3, platform 0x40 (Vita), anahtar rev 5, `self_type` 8 (NPDRM APP) |
| `eboot.bin` iç ELF'i | 6.179.568 bayt (segmentler deflate), 5 program başlığı, ELF başlığı 0xa0'da |
| Sistem modülleri | `libc`, `libfios2`, `libsmart`, `libult` — hepsi geçerli SELF |
| Oyun verisi | `rom/data.psarc` 2,08 GB; `rom/movie/*.avc`; `rom/sound/song/pv_*.ogg` |

Bu sonuçlar, klicensee türetiminin ve PFS anahtar zincirinin (HMAC → F00D wrap → CBC-CTS) doğru
olduğunun kanıtı: yanlış bir anahtarla tek bir sektör ICV'si bile tutmaz. `eboot.bin`'in iç ELF'i
6.18 MB iken dosyanın 3.13 MB olması normaldir — SELF segmentleri deflate sıkıştırılmıştır.

## 3.6 M2 doğrulama sonuçları (SELF → ELF)

| Ölçüm | Değer |
|---|---|
| Metadata anahtarı | `self_type` 8 (APP), keyrev 5; NPDRM appinfo'da sysver 0x0 → rev 5 penceresi tüm sürümleri kapsar |
| NPDRM | klicensee `work.bin`'den; çift sarma AES-128-CBC |
| Segmentler | 5 / 5 deflate, hepsi açıldı |
| Çıktı | 6.179.568 bayt ELF32 ARM EABI5, `e_entry` 0x004495E0, 5 phdr |
| Süre | 0.1 s (release) |
| Bütünlük | SHA-256 kontrol girdisi eşleşti — yanlış anahtar sert hata |
| Sistem modülleri | `libc` 408.840, `libfios2` 245.176, `libsmart` 2.232.920, `libult` 114.016 bayt — hepsi özet doğrulandı |
| Testler | 44 geçti (28 container + 16 core), clippy `-D warnings` ve fmt temiz |

`divaxctl self` çıktısı `file` ile `ELF 32-bit LSB ARM, EABI5` olarak doğrulandı; çözülen ağaçtaki
`libc`, `libfios2`, `libsmart`, `libult` SELF'leri de aynı yoldan geçer.

### 3.6.1 Yükleme ve fonksiyon keşfi (`divax-loader` + `divax-analyze`)

`divaxctl analyze --file eboot.elf` — 4,9 MiB metin, tek çekirdek, release:

| Ölçüm | Değer |
|---|---|
| Modül | `app_psp2_r`, metin `0x81000000–0x814edef8` |
| Dışa aktarım | 1 fonksiyon (`module_start`), 3 değişken |
| İçe aktarım | 45 kitaplık, 535 fonksiyon, 12 değişken |
| NID çözümü | 535 / 535 adlandırıldı (9.683 satırlık tablo) |
| Keşfedilen fonksiyon | **19.477** (19.449 Thumb, 28 ARM) |
| Kaynak dağılımı | 1 export, 1.888 çağrı, 14.886 prolog, 1.483 yaprak, 1.219 işaretçi |
| Çağrı | **66.784** → 47.264 fonksiyon, 19.495 import, 23 metin dışı |
| Çözülemeyen çağrı | **2** hedef |
| Kapsanan metin | 2.677.334 / 5.168.888 bayt (%52) — kalanı veri ve literal havuzları |
| Süre | 0,2–0,9 s (JSON çıktısı dahil) |
| `SceLibc` kontrolü | 1.705 fonksiyon (1.072 export), 0 çözülemeyen çağrı |

Yöntem: metin bir kez doğrusal taranarak tüm prologlar ve doğrudan `bl` hedefleri önceden entry
olarak kaydedilir (bir fonksiyonun komşusunun kodunu yutmasını bu engeller); sonra her entry kendi
gövdesini yürür; `bl` hedefleri kuyruğa girer; `tbb`/`tbh` tabloları, tablodan önceki `cmp rN, #imm`
sınırıyla birlikte izlenir (sınırı bulunmayan tablo, diğer dolaylı dallanmalar gibi son kabul edilir);
en sonda görüntüdeki kod işaretçileri zayıf kanıt olarak denenir. Kalan 2 çözülemeyen hedeften biri referansın girişi (bkz. 3.6.2), diğeri iki tarafta da
bir gövdenin içine düşüyor; ikisi de bir sonraki geçişte sınır düzeltmesi isteyen yerler.

Kabul kriteri karşılandı: keşfedilen fonksiyon sayısı raporlanıyor ve her çağrı ya bir fonksiyona ya
bir import stub'ına çözülüyor; çözülemeyenler listeleniyor.

### 3.6.2 Referans analizle karşılaştırma (`nativ/recompiler/analyze.py`)

Aynı `eboot.elf`, Capstone 5.0.7 ile çalışan referans analizle karşılaştırıldı
(`tools/compare_analysis.py`; iki tarafın da JSON çıktısı üzerinden; referans 57 s, bizimki 0,2 s):

| Ölçüm | Referans | Bizim |
|---|---|---|
| Fonksiyon girişi | 17.903 | 19.477 |
| Ortak | — | **17.780** (referansın %99,3'ü) |
| Yalnız referansta | — | 123 (46'sı bizim bir gövdemizin içinde, 77'si hiç yürünmemiş) |
| Yalnız bizde | — | 1.697 (745'i referans gövdesinin içinde, 952'si dışında) |
| ARM girişi | 0 | 28 |
| Gövde kapsamı | 4.443.210 bayt / 8.974 aralık | 2.677.334 bayt / 13.301 aralık |
| Çözülemeyen çağrı | — | 2 |

`SceLibc` üzerinde ikinci kontrol: referans 1.624, bizim 1.705 giriş, 1.591 ortak (%98,0), 0
çözülemeyen çağrı.

Farkların okunuşu:

- **Kaçırdığımız 123 girişin 77'si hiç yürünmemiş**: 47'si `bx lr` ile başlayan prolog'suz yaprak
  (kendisinden önce kapsanmış bir sonlandırıcı yok), 30'u 32-bit bir komutla başlayan ve statik
  kenarı olmayan blok — bunlara yalnız dolaylı dallanma (`ldr.w pc`, fonksiyon işaretçisi) ulaşır.
  Kalan 46'sı bizim bir gövdemizin içinde: orada eksik olan fonksiyon değil, sınır.
- **Fazla bulduğumuz 1.697 girişin 952'si `bx lr` yaprak kuralından** geliyor: kısa gövde, kendinden
  önce biten bir fonksiyonun hemen ardında. Referans da bu kuralı kullanıyor, ama gövdeleri daha
  uzun olduğu için (kendi yürüyüşü komşuların kodunu da kapsıyor) aday sayısı daha az.
- **Gövde kapsamı farkı (2,7 MB / 4,4 MB) bir hata değil model farkı**: referans her fonksiyonu
  bağımsız yürütüp komşularının kodunu da gövdesine katıyor; biz girişler arasında duruyoruz. Giriş
  kümeleri bu yüzden karşılaştırılabilir, gövde aralıkları birebir değil.
- Kalan iki çözülemeyen çağrı: `0x812fc29c` referansın girişi (bizde yok), `0x8141ddcc` iki tarafta da
  bir gövdenin içinde.

Karşılaştırma aracı kalıcı: `python3 tools/compare_analysis.py <referans.json> <bizim.json>`; her iki
analiz de `--json` ile aynı biçimde yazılıyor.

## 3.7 M3 durumu (kod üretimi)

İki yeni crate: `divax-rt` (konuk adres uzayı ve CPU durumu) ve `divax-codegen` (çözme → IR →
yürütme → Rust emisyonu). Yöntem, M2'deki analizde tutulan ilkeyi sürdürüyor: **semantiği iki kez,
birbirinden bağımsız yaz** ve bit-bit karşılaştır.

| Parça | Ne yapıyor | Durum |
|---|---|---|
| `divax-rt::GuestMemory` | 4 GiB düz blok, konuk adresi = ofset, hizalama serbest, LE | tamam |
| `divax-rt::Cpu` | r0–r15 + CPSR, koşul değerlendirme, bayrak yardımcıları | tamam |
| `divax-codegen::ir` | tek `Insn` tipi: veri işleme, kaydırma, çarpma/bölme, yükle/kaydet, LDM/STM, dallanma, genişletme, IT bloğu | tamam |
| `divax-codegen::decode` | Thumb 16-bit **ve** 32-bit Thumb-2 tamsayı çekirdeği: DP (modified/plain immediate, shifted/register), `MOVW`/`MOVT`/`ADDW`/`SUBW`, `LDR`/`STR` (imm/reg/post/pre), `LDRD`/`STRD`, `LDM`/`STM`, uzun çarpma, `BL`/`BLX`/`TBB`/`TBH` | tamam |
| `divax-codegen::exec` | IR'yi `Cpu` üzerinde yürütür (IR'nin semantik tanımı) | tamam |
| `divax-codegen::interp` | bağımsız referans yorumlayıcı: kendi bit alanları, kendi bayrak kodu | tamam |
| `divax-codegen::emit` + `runtime helpers` | fonksiyon başına `unsafe fn`, blok bazlı `loop`+`match`, yardımcı kütüphane | tamam |
| Bitfield (`BFC`/`BFI`/`SBFX`/`UBFX`), uzun çarpma, exclusive/lock (`LDREX`/`STREX` — doğru boyutla `Unsupported`) | | tamam |
| `SSAT`/`USAT`, `SMLAL*` ailesi | oyunda neredeyse yok | trap |
| Skaler VFPv3 | `divax_rt::vfp` (FPSCR FZ/DN, NaN kuralları, zincirli VMLA), `decode/vfp.rs` | tamam (3.7.2) |
| NEON | `divax_rt::neon` + `decode/neon.rs` (3.7.3) | tamam; doyuran kaydırma/çift çarpma, f16, sabit noktalı VCVT, VRSQRTE trap |
| ARM (32-bit) modu | oyunda yok (yalnızca loader'ın doldurduğu 535 saplama); bkz. 3.7.4 | gerekmiyor |

Doğrulama sonuçları:

| Ölçüm | Değer |
|---|---|
| Golden test (rastgele 16-bit Thumb, IR yolu vs referans yorumlayıcı) | **146.929 komut bit-bit aynı**, 0 ayrışma; referansın çalıştırıp IR'nin reddettiği komut artık hata |
| Karşılaştırılan durum | 16 yazmaç, N/Z/C/V, tüm konuk belleği |
| Emisyon round-trip | üretilen Rust gerçekten `rustc` ile derlendi; çalıştırıldığında IR yürütücüsüyle aynı sonucu verdi |
| IT bloğu | ARMv7-A Tablo A7-1'in 15 maskesinin tamamı test edildi |
| Capstone ile komut boyu uyumu (gerçek kod, 1,49 M komut) | **%100** — 0 uyuşmazlık, 11 sözcüğü Capstone tanımıyor (`divaxctl dump` + `tools/compare_decode.py`) |
| Capstone ile komut **türü** uyumu (çevrilen 1,77 M komut) | 26 çelişki, hepsi Capstone'un geçersiz saydığı sözcükler (`tools/census_mnemonics.py --check`) |
| Emisyon diferansiyel testi | 10.000 rastgele 16/32-bit, VFP ve NEON komutu (~1.900 VFP, ~1.650 NEON): üretilen Rust derlenip **çalıştırılıyor**, yürütücüyle yazmaç/CPSR/d0–d31/FPSCR/bellek özeti birebir aynı |
| Üretilen crate örneklemi | oyunun her yerinden 708 fonksiyon (351'i VFP içeren) `cargo check` ile hatasız |
| Gerçek `eboot.elf` üzerinde `divaxctl codegen` | 19.067 fonksiyon (yalnızca gövde aralıkları), **1.630.418 komut çevrildi** (ortak kuyruklar her fonksiyonda tekrar), 759 çevrilmedi (trap), 275 s, 384 MB kaynak; en büyük fonksiyon 0,96 MB |
| 32-bit semantik testleri | 13 hedefli test: writeback (pre/post), `LDM`/`STM`, `LDRD`/`STRD`, uzun çarpma, bitfield, `MOVW`/`MOVT` |
| `divaxctl census` | çevrilemeyen komutların kodlama grubuna göre dağılımı (veriye dayalı önceliklendirme) |
| `divaxctl decode` | gerçek metinde IR dökümü; çözülemeyen sözcükler `<undecoded>` olarak işaretlenir |
| Testler | 141 geçti; clippy `-D warnings` ve fmt temiz |

32-bit desteği, tahminle değil **gerçek binary üzerinde ölçerek** yazıldı. `divaxctl dump` her
komutu satır satır yazar, `tools/compare_decode.py` aynı halfword'leri Capstone'a verip komut
boyunu karşılaştırır; `divaxctl census` da çevrilemeyenleri kodlama grubuna göre sayar. Döngü şu
oldu: ölç → en büyük grubu seç → Capstone ile bit alanlarını ampirik olarak çıkar → düzelt → yeniden
ölç. 3124 uyuşmazlık bu yolla 38'e indi.

Ortaya çıkan ve düzeltilen gerçek kodlama hataları:

- `BL` ile `BLX` biti ters yorumlanıyordu: ikinci halfword'ün bit 12'si **temizse** `BLX`.
- `op1`/`op2` ikilisiyle gruplama yanlıştı: `op2` alanı çoğu grupta `Rd`/`Rt` alanıyla çakışıyor.
  Dispatch artık birinci halfword'ün yapısına göre yapılıyor.
- Modified immediate ile plain binary immediate ayrımı **`lo` bit 9**'da, ters yönde.
- `ThumbExpandImm`'de döndürme `imm12[11:7] * 2`; ilk sürüm `imm8`'i yanlış rotasyona sokuyordu.
- `LDRB`/`LDRH`/`LDR.W` boy seçimi `lo` bit 6..5'te, `lo` bit 8..7 değil.
- `LDM`/`STM` yön bitleri: bit 6 = L, bit 5 = W, bit 8 = DB; ilk sürüm bit 7'yi load sanıyordu.
- `SMULL`/`UMULL` `lo[7:4] = 1000/1010`; imzalılık bit 5'te.
- `CMP`/`CMN`/`TST`'in 32-bit formları `Rd = PC` ile kodlanır; bunları ayrı opcode sanmak
  yerine `rd == PC` kontrolüyle flag-only forma çevirmek gerekiyordu.

Golden testin bulduğu gerçek hatalar (hepsi düzeltildi, yöntemin değeri burada): taşma bayrağının
`V = (a^b) & (a^r) & 0x80000000` kuralı yerine aralık karşılaştırmasıyla hesaplanması; mantıksal
komutların C bayrağını yanlışlıkla sıfırlaması; `MUL`'ün yanlış kayıt çiftini kullanması; `REV16` ve
`REVSH`'ın hatalı bit permütasyonu; `NEG`'in `RSB Rd, Rm, #0` yerine `wrapping_sub` ile
yazılması; `CMN`'in `ADC` olarak çözülmesi; `BX`/`POP {pc}` sonrası r15'in hizalanmaması; ve
`1101` bloğunun tamamının koşullu dallanma olması (koşul 1110 `UDF`, 1111 `SVC`).

Kapsam dışı komutlar üretilen kodda `trap()` ile işaretlenir; sessizce atlanmaz — bir eksik çeviri
çalışma anında gürültülü biçimde durur.

### 3.7.1 Tek semantik çekirdek ve Capstone sınıf kontrolü (1 Aralık 2026)

Bu turda doğrulama zinciri baştan sıkılaştırıldı; bulunan hataların çoğu **sessizdi** (trap değil,
yanlış kod):

- **Tek tanım.** Tamsayı ALU, kaydırıcı, bayraklar (`AddWithCarry`, `Shift_C`) ve tüm bellek
  işlemleri (`load/store`, `LDM/STM`, `PUSH/POP`, extend, bitfield, uzun çarpma, bölme)
  `divax_rt::alu` ve `divax_rt::ops`'ta. Yürütücü de üretilen Rust da aynı fonksiyonları çağırıyor;
  `helpers.rs.txt` artık yalnızca `trap`/`fault`/`jump`. Önceki emitter sadece N/Z yazıyordu
  (C/V hiç), `load_x`/`ldrd`/`strd` gibi var olmayan yardımcıları çağırıyordu ve çıktısı derlenmiyordu.
- **Gerçek round-trip.** Eski test üretilen kodu derliyor ama çalıştırmıyordu. Yenisi 6.000 rastgele
  komutu derleyip çalıştırıyor ve yürütücüyle karşılaştırıyor.
- **Capstone sınıf kontrolü.** `divaxctl dump` artık 6. sütunda IR biçimini yazıyor;
  `tools/census_mnemonics.py --check` bunu Capstone'un mnemoniğiyle eşliyor. İlk çalıştırmada
  ~23.000 sessiz yanlış çeviri çıktı: `LDRSB/LDRSH` işaretsiz, immediate shift'ler PC'den `ORR`,
  `MUL/MLA` ve döndürmeli extend'ler register shift, `CMN #imm` → `CMP`, NEON yükleri tamsayı
  store, `[Rn,#-imm8]` → `+0xC0x`, `ThumbExpandImm`'de `i` biti yanlış halfword'den ve çoğaltma
  desenleri eksik, 32-bit literal yüklerde `Align(PC,4)` yok.
- **16-bit tablo.** `0x8000`'den itibaren opcode tablosu bir bit kaymıştı (`str rX,[sp,#n]` → `adr`,
  `ldrh` → SP-göreli, LDM hiç yok, `add/sub sp` maskesi yanlış). Referans yorumlayıcı aynı tabloyu
  taşıdığı için golden test bunu göremedi; ayrıca yorumlayıcıda `ADC/SBC` hiç yoktu.
- **Yürütücü.** `SBC/RSC` taşıma bitini ters kullanıyordu; `ADC/SBC` taşması kayboluyordu;
  döndürmeli extend sonucu ikinci kez döndürüyordu; `POP {pc}`/`LDR pc`/`LDM {..,pc}` dallanma değil
  düz yazmaçtı (fonksiyon dönüşü hiç dönmüyordu).
- **Sürücü.** Çözülemeyen sözcükler `codegen`'de sessizce atlanıyordu; artık `trap`. IT durumu tüm
  yürüyüşlerde taşınıyor; IT içinde koşulsuz IR biçimleri (Bx/Push/Pop/…) trap. 16-bit DP komutları
  IT içinde bayrak yazmıyor. PC'ye yazan diğer biçimler ve UNPREDICTABLE kodlamalar trap.

Açık kalanlar: 32-bit Thumb için bağımsız referans yorumlayıcı yok (şimdilik Capstone sınıf kontrolü
+ hedefli testler); `TEQ`, `MLS`, `SXTA*`, `SSAT/USAT`, `LDREX/STREX` IR'de yok (trap); `call`/`jump`
M4'ün blok dağıtıcısına kadar geçici (`jump` unwind ediyor); 440 MB'lık tek dosya derlenemez —
modüllere bölme ve blok birleştirme M8/M11 işi.

### 3.7.2 Skaler VFPv3 (1 Aralık 2026)

- **Durum:** `Cpu`'ya `d[32]` (s2n/s2n+1 = d n'nin alt/üst sözcüğü) ve `fpscr` eklendi.
- **Semantik tek yerde:** `divax_rt::vfp`. Değerler ham bit olarak taşınıyor; IEEE aritmetiğini host
  yapıyor, ARM'a özgü kurallar FPSCR'den uygulanıyor: **FZ** (denormal giriş = işaretli sıfır,
  denormal sonuç sıfıra), **DN** (her NaN sonucu varsayılan NaN), DN kapalıyken `FPProcessNaNs`
  (önce sinyalli, sonra sessiz NaN, sessizleştirilerek), geçersiz işlemde varsayılan NaN.
  Vita thread'leri `FPSCR = DN|FZ` ile başlıyor (Vita3K `SCE_KERNEL_THREAD_INITIAL_FPSCR`);
  `FPSCR_VITA_INITIAL` bu değer. `VMLA` ailesi VFPv3'teki gibi **zincirli** (çarpım önce
  yuvarlanır), `VFMA` gibi kaynaşık değil; testi bunu ayırt ediyor.
- **Decoder:** `decode/vfp.rs`, ARM ARM A7.5–A7.9. Thumb VFP sözcüğü `(lo<<16)|hi` ARM
  kodlamasıyla aynı düzende. Tek duyarlıkta `Vx:X`, çiftte `X:Vx`.
- **Doğrulama:** Capstone sınıf kontrolüne VFP eşlemesi ve **operand kontrolü** eklendi
  (`dump`'ın 7. sütunu: yazmaçlar, VLDR/VSTR ofseti, VMOV sabiti) — 86.543 VFP komutunun hepsi
  uyumlu. Round-trip testi VFP durumunu da karşılaştırıyor; 7 hedefli semantik testi.
- **Modellenmeyenler:** yalnızca round-to-nearest (Vita'nın modu); FPSCR birikimli istisna bitleri;
  FZ'nin "yuvarlamadan önce" küçüklük ölçütü (host yuvarlanmış sonuca bakıyor — 2^-126 sınırında
  tek ulp'lik fark olabilir); yarım duyarlık ve sabit noktalı `VCVT`, `VFMA` (VFPv4, A9'da yok),
  8/16-bit lane `VMOV`, `VDUP` → trap.
- **Bağımsız semantik kâhini yok:** VFP semantiği için bağımsız ikinci uygulama yok (Capstone
  yalnızca kodlamayı doğruluyor). Unicorn (QEMU tabanlı ARM emülatörü) eklenirse hem 32-bit
  Thumb'ın hem VFP'nin rastgele diferansiyel testi yapılabilir.

### 3.7.3 NEON (1 Aralık 2026)

- **Tek tanım:** `divax_rt::neon::Neon` bir komutu tüm operandlarıyla tarif ediyor, `neon::exec`
  yürütüyor. Yürütücü çözülmüş değeri, üretilen kod aynı değeri Rust literal'i olarak (`syntax`
  modülü adları kapsama sokuyor) `exec`'e veriyor; derleyici sabit üzerinden özelleştirebiliyor.
- **Kayan nokta:** Advanced SIMD FPSCR'yi yok sayar ve her zaman "standart FPSCR değerini" (FZ=1,
  DN=1, en yakına yuvarlama) kullanır; uygulama bunu yapıyor. `VRECPE` ARM ARM'ın tamsayı
  algoritmasıyla bit-bit (2,0 → 0x3EFF8000). Doyum FPSCR.QC'yi set ediyor.
- **Kapsam:** üç yazmaç aynı uzunluk, kaydırma, uzun/dar, skalerli, çeşitli, değiştirilmiş sabit,
  VEXT/VTBL/VTBX/VDUP, 8/16-bit lane VMOV ve tüm VLD1–4/VST1–4 biçimleri. Trap: doyuran kaydırmalar
  ve çift çarpmalar (VQSHL, VQDMULL…), f16, sabit noktalı VCVT, VRSQRTE.
- **Doğrulama:** Capstone kontrolü NEON için mnemonik + veri türü (f32/u/s/p) + işaretlilik +
  yazmaç/indeks/kaydırma karşılaştırıyor; ilk turda **gerçek bir semantik hata** buldu:
  `VSHL/VRSHL` (yazmaç) değerini Dm'den, kaydırma miktarını Dn'den alır — ters yazılmıştı.
  Yönergenin UNDEFINED dediği hizalama/indeks kodlamaları (ve (0) bitleri dolu VDUP/VMOV) artık
  trap. Round-trip'te ~1.650 NEON vakası; 6 hedefli test + rt'de 7 birim testi.
- **Yürüyücü düzeltmesi:** çözülemeyen 32-bit Thumb sözcükleri (ilk halfword 11101/11110/11111)
  artık 4 bayt ilerletiyor; önceden 2 bayt ilerleyip hizayı kaydırıyordu. Boyut uyuşmazlığı 0.
- **ARM modu bulgusu:** kalan "geçersiz" sözcüklerin bir kısmı ve 535 `vrhadd.u16` aslında ARM
  modunda kod (`0xE12FFF1E` = `bx lr` saplamaları). Analiz 28 ARM fonksiyonu buluyor ama yürüyücü
  hepsini Thumb çözüyor; M3'ün son parçası bu.
- **Derleme ölçeği:** NEON içeren 120 gerçek fonksiyon (3,5 MB) `cargo check`'ten 2,5 s'de
  hatasız geçiyor. Ama tek fonksiyon başına üretilen kaynak çok büyüyebiliyor: 24 fonksiyon 1 MiB'ı
  aşıyor, en büyük üçü (`0x8147e0ac` 27 bin, `0x814a8a8c` 32 bin, `0x814b8428` 16 bin komut)
  4–9 MiB ve rustc bunlarda süper-doğrusal yavaşlıyor. Üçü de ARM kodu ve verinin yoğunlaştığı
  `0x8144…0x814c` bölgesinde — büyük ihtimalle sınırı yanlış çizilmiş bölgeler. ARM modu işiyle
  birlikte ele alınmalı; kalanı için blok birleştirme/fonksiyon bölme M8/M11 işi.

### 3.7.4 "ARM modu" ve analizörün dört hatası (1 Aralık 2026)

ARM moduna başlarken çıkan sonuç: **bu oyunda import saplamaları dışında ARM kodu yok.**
Analizörün bulduğu 28 "ARM fonksiyonu"nun hepsi sahteydi: bir Thumb fonksiyonunu bitiren `bx lr`
(`0x4770`) ile sonrakini başlatan `push.w`'nin (`0xE92D…`) birlikte ARM sözcüğü `0xE92D4770` =
`stmdb sp!, {…, lr}` gibi okunması (biri de 4'e hizalı bile değildi). ARM kodu çevirmek yerine iş,
Thumb tarafını gerçekten doğru sınırlamaya dönüştü ve analizörde dört gerçek hata çıktı:

1. **Dal hedefi hizalaması:** walk yalnızca `target & 3 == 0` olan dal hedeflerini izliyordu —
   ARM kuralı. Thumb'da hedefler 2 bayt hizalı; dal hedeflerinin yarısı atlanıyordu.
2. **`BLX Rm` = Stop:** dolaylı çağrı dönüyor ama walk orada bitiyordu.
3. **`B<c>.W` (T3) ofseti:** koşullu geniş dallar T4 (koşulsuz) formülüyle hesaplanıyordu;
   doğrusu `SignExtend(S:J2:J1:imm6:imm11:0)`, koşul `low[9:6]`, `cond = 111x` dal değil.
   (`PLD`/`PLI` de "PC'ye yükleme" sanılıp walk'u bitiriyordu.)
4. **Kodun sonu:** Vita ELF'inde ilk segment `.text`, `.sceStub.text` ve ardından salt-okunur
   verilerdir. Saplama bloğundan sonrası (700 KB) veri: gerçek koddan 105.803 çağrının yalnızca
   biri (o da metin dışına) oraya gidiyor ve komut karışımı sıfır baytlarla dolu. Kod artık
   `[metin başı, ilk saplama)`; saplama bloğu (535 × 16 bayt, `mvn r0,#0; bx lr`) ve sonrası
   fonksiyon değil.

Ayrıca ARM tarafındaki `BL`/`BLX` hedef türleri yer değiştirmişti (ARM'dan `BL` ARM'a, `BLX`
Thumb'a gider; `H` biti +2 bayt) ve bunu kilitleyen bir test vardı; ARM girişleri artık 4 bayt
hizalı olmak zorunda, Thumb prologu 2 bayt ilerideyse ARM aday reddediliyor.

**Codegen artık analizörün gövde aralıklarını** çeviriyor ("giriş → sonraki giriş" değil): literal
havuzları, tablo baytları, dolgu, saplamalar ve veri bölgeleri kod sanılmıyor. Giriş aralığı önce
geliyor; her aralığın sonuna, düşme halinde doğru adrese `jump` eden bir sentetik `B` ekleniyor.
`add Rd, pc` (16-bit) de artık çevriliyor: PC okuması bu komutun adresi + 4, yani sabit.

Sonuç (gerçek `eboot.elf`): 19.067 fonksiyon, hepsi Thumb; kodun **%96,9'u** yürünüyor (önce
%51,8); 115.036 çağrı (önce 66.784); **çözülemeyen çağrı 0** (önce 2). Gerçek kod 1.493.640 komut;
746'sı hariç çevriliyor; Capstone çelişkisi 0. En büyük 20 fonksiyon (12 MB) `cargo check`'ten
hatasız ama 3 dakikada geçiyor — 384 MB'lık tüm crate için M8/M11'deki blok birleştirme ve modüllere
bölme şart. Analizin nativ referans analizörüyle karşılaştırması (önceki %99,3) bu düzeltmelerden
önce ölçülmüştü; yeniden çalıştırılmalı.

### 3.7.5 LDREX/STREX (1 Aralık 2026)

- **Semantik (`divax_rt::ops`):** `LDREX` adresi, boyutu ve okuduğu değeri `Cpu::exclusive`'e
  kaydeder; `STREX` rezervasyon aynı adres/boyut için duruyorsa host belleğinde **atomik
  compare-and-swap** (okunan değer → yeni değer) yapar: başarı 0, başarısızlık 1, rezervasyon her
  durumda biter. Böylece M4'te her guest thread'i bir host thread'i olduğunda da (Vita 4 çekirdek)
  atomiklik korunur; dynarmic/QEMU gibi ABA'ya toleranslı. Hizasız adres hizalama hatası → guest
  fault. `CLREX` rezervasyonu siler. `GuestMemory::compare_exchange` sayfa hizalı tabanı kullanır.
- **Çözüm (A6.3.8):** kelime biçimi `imm8*4` ofsetli; B/H/D biçimleri op3 ile. SP/PC veri yazmacı,
  durum yazmacının veri/taban yazmacıyla aynı olması, `LDREXD Rt == Rt2` → trap. Bariyerler
  (`DMB/DSB/ISB`) oyunda yok, trap.
- **Test:** 4 thread × 1.000 LDREX/STREX artırma döngüsü tam 4.000 veriyor; oyunun kodlamalarıyla
  arttırma, başarısızlık, CLREX, bayt/yarım/çift kelime testleri.

## 3.8 M4 durumu: oyun çalışmaya başladı (2 Aralık 2026)

İlk dilim, M4'ün asıl işine (çekirdek nesneleri, dosyalar, libc) geçebilmek için üretilen kodun
gerçekten çalışabilir olmasıydı. Sonuç: **oyunun `module_start`'ı çalışıyor**; libc/C++ çalışma
zamanı başlangıcını, oyunun kendi bellek ayırıcısının kurulumunu, 15 sistem modülü yüklemesini ve
ilk senkronizasyon nesnelerini geçip **`sceGxmInitialize`'da** (grafik) duruyor.

- **Yükleme ve relokasyon (`divax-loader::reloc`):** modül `ET_SCE_RELEXEC` ve iki `PT_SCE_RELA`
  akışı (126.171 yama) taşıyor. Vita3K'nın `relocation.cpp`'si referans alınarak 0–9 biçimlerinin
  hepsi yazıldı. Tercih edilen tabanda (0x81000000 / 0x814ee000) uygulanınca **hiçbir sözcük
  değişmiyor**: dosya bu adreslere bağlı, yani statik çevrilen tüm sabitler orada geçerli
  (`divaxctl reloc`). Kaydırılmış tabanla akıl sağlığı kontrolü: veri segmentinde 5.527 değişikliğin
  hepsi tam `+kaydırma`, MOVW/MOVT alanları doğru yeniden yazılıyor.
- **Çalıştırma modeli (`divax_rt::exec`, emitter):** fonksiyon = `loop`+`match` ama artık **temel
  blok** başına kol; yerel dallar `block = N; continue`, çağrılar Rust çağrısı (aynı modüldeyse
  doğrudan, değilse dağıtıcı) + dönüş adresi kontrolü, dönüşler `return`, kuyruk çağrıları ve
  dolaylı dallar dağıtıcıdan. TBB/TBH düzeltildi (IR'de Rn/Rm yoktu, taban yanlıştı, emit no-op'tu).
  Durdurma koşulları (`Stop`: çevrilmemiş komut, bellek hatası, bilinmeyen hedef, eksik import,
  beklenmeyen dönüş, çıkış) thread başına yakalanıyor. Diferansiyel round-trip yeni modelle de
  10.000/10.000.
- **Yorumlayıcı geri dönüşü (`divax-boot::interp`):** derlenmiş karşılığı olmayan fonksiyonları aynı
  decoder ve yürütücüyle çalıştırır; yalnızca kod bölgesinde. 384 MB'lık kaynağı derlemeden oyun
  hemen çalışabiliyor; derlenen fonksiyonlar şeffafça devreye girer. ~7–10 M komut/sn.
- **Önyükleme (`divax-boot`):** segmentleri bağlı adreslere yükler, 535 import saplamasını NID'lere
  bağlar, `sce_process_param` → `sceLibcParam`'ı okur. **Oyun libc ayırıcısını değiştiriyor**
  (`malloc_replace`): SceLibc'nin yaptığı gibi `malloc_init` ve TLS ayırıcısının `init`'i önce
  çağrılıyor, `malloc/free/calloc/realloc/memalign` oyunun kendi fonksiyonlarına gidiyor.
- **HLE (`divax-boot::hle`, `kernel`):** *(4 Aralık 2026'da tamamen kaldırıldı; bkz. NATIVE.md, "No HLE left".)* ada göre kayıt; şu an 140+ import: bellek/dizgi, libc
  yığını, C++ çalışma zamanı, SceLibm'in tamamı (hard-float ABI — oyunun kendi çağrılarından
  doğrulandı), zaman, bellek blokları (Vita3K'nın boyut/hizalama kuralları), LwMutex/LwCond/
  semafor/thread (her guest thread bir host thread; tek kilit + tek koşul değişkeni). Hata kodları
  Vita'nınkiler.
- **Tanılama:** `DIVAX_TRACE_IMPORTS` (her HLE çağrısı), `DIVAX_STEP_LIMIT` (çağrı yığınıyla
  durdurma), `DIVAX_PEEK` (bellek dökümü), `divaxctl imports` (uygulanan/eksik importlar).
- **Bulunan hata:** null fonksiyon işaretçisine çağrı yorumlayıcıyı adres 0'dan "çalıştırıyordu";
  artık yalnızca kod bölgesi yorumlanıyor ve çağıran raporlanıyor. Kök neden libc parametrelerinin
  okunmamasıydı.

### 3.8.1 M4 kabul ölçütü: ilk kare istendi (2 Aralık 2026)

Oyun init yolunu tamamlıyor ve **ilk karesini istiyor**: `sceDisplaySetFrameBuf` (960×544, satır
1024 piksel, biçim 0) ve GXM görüntüleme kuyruğu geri çağrısı. 74 saniyelik koşuda 512+ kare
gösterildi (yorumlayıcıyla ~7 kare/sn); oyun ana döngüsünde (`sceDisplayWaitVblankStartMulti(2)`,
ses thread'i, NGS güncellemesi) dönüyor ve açılış videosu için `sceVideodecInitLibrary`'ye ulaşıyor.

```
divaxctl run --file eboot.elf --app <çözülmüş ağaç> --modules <çözülmüş sce_module ELF'leri>
```

- **Çoklu modül, LLE:** oyunla gelen `libc.suprx` ve `libfios2.suprx` Vita3K'nın varsayılanı gibi
  gerçek kodlarıyla çalışıyor (0xE0000000'dan itibaren kaydırılıp relokasyon uygulanarak). Importlar
  önce yüklü modüllerin exportlarına (`Program::link`), yoksa HLE'ye bağlanıyor. Değişken importları
  (`__sce_libcparam`, `__stack_chk_guard`) Vita3K'nın var-import relokasyon biçimleriyle bağlanıyor
  (`reloc::apply_variable`). `module_start` dönünce süreç diğer thread'lerle yaşamaya devam ediyor
  (`DIVAX_RUN_SECONDS`); `sceKernelExitThread` ile biten `module_start` dönüş sayılıyor.
- **Thread TLS:** her guest thread Vita düzeninde 0x800 baytlık kernel TLS alanı (thread kimliği,
  yığın sınırları, yığın koruması…) + programın TLS şablonu alıyor; TPIDRURO ve
  `sceKernelGetTLSAddr` aynı alanı gösteriyor.
- **Yeni komutlar (libc/libfios2'de):** paralel toplama/çıkarma ailesi + SEL (GE bayrakları),
  SXTA*/UXTA*, DMB/DSB/ISB, `MRC p15 c13` (TPIDRURO), VCVTB/VCVTT (f16). Semantikler `divax_rt`'de,
  birim testli; libc'de 82.834, libfios2'de 47.076 komut Capstone ile **0 çelişki**.
- **HLE katmanları:** host-side GXM (bağlamlar, render target, yüzeyler, gölgelendirici yamalayıcı,
  GXP parametre sorguları, varsayılan uniform tamponları, sahneler, görüntüleme kuyruğu thread'i),
  SceUlt (her ulthread bir host thread), SceIo (`app0:` salt okunur, `ux0:`/`savedata0:` veri
  klasöründe), SceRtc, SceAppUtil kayıtları, Ctrl/Touch/Motion/Display/Audio, ortak diyaloglar
  (hemen kapanır), Np/Net (çevrimdışı), Audiodec (AT9 yapılandırmasından doğru boyutlarla sessiz),
  NGS (Vita3K'nın NGS-kapalı davranışı), kamera (kullanılmıyor).
- **Bulunan hatalar:** `memchr(s, c, SIZE_MAX)` (strlen yerine) 4 GiB okumaya çalışıyordu;
  `module_start` dönünce misafir belleği serbest bırakılıp diğer thread'ler çöküyordu.

### 3.8.2 Video ve JPEG; oyun menülere ilerliyor (2 Aralık 2026)

- **SceAvcdec** (`divax-boot::video`): Vita3K'nın sözleşmesi (bellek boyutu, sınırlar, tutamaç,
  `SceAvcdecPicture` alanları). Her erişim birimi akışın boyutunda ve birimin PTS'iyle bir **siyah
  kare** veriyor; H.264 çözme sonraya. `opening.avc` uçtan uca oynuyor (2.787 kare).
- **SceJpeg/SceJpegEnc** (`divax-boot::jpeg`): çözme zune-jpeg ile; konsolun düzlemsel YCbCr
  düzeni (Vita3K `calculate_pitch_info`'daki pitch'ler, 1/2/4/8 küçültme) yeniden kuruluyor.
  Kodlama burada yazılmış baseline JPEG kodlayıcıyla (Annex K tabloları, oran 0..255 → ölçek
  1..16). Renk dönüşümü JFIF tam aralık; `BT601` bayrağıyla sınırlı aralık. Gidiş-dönüş testi:
  kodlayıcı çıktısı bağımsız çözücüyle > 35 dB PSNR.
- **ScePhotoExport** (`ux0:picture/`), `sceKernelLoadStartModule` (paketli modüller zaten
  yüklü), `sceClibMemcpy_safe`, bölme-sıfır işleyicileri.
- **`divaxctl imports --modules <dir>`** LLE modüllerden gelenleri `↪` ile işaretliyor: **535
  importun 508'i** karşılanıyor; eksik olan yalnızca SceNpTus (çevrimiçi depolama, 27).
- **`DIVAX_PRESS=30:start,40:cross,...`**: zamanlanmış tuş girişi. Bununla oyun açılış videosunu
  geçip menü müziğine (`bgm1_master.ogg`) ve bir şarkı önizlemesine (`pv_824.ogg`) ilerliyor;
  180 saniyelik koşu durmadan sürüyor.

## 3.9 M6 durumu: GXM çizim hattı (2 Aralık 2026)

**Sıra kararı.** Bu makinede Vulkan sürücüsü (KosmicKrisp) yok; M8'de bileşen olarak inecek. M6'nın
kabulü zaten "kayıtlı draw stream'in Vulkan ve **referans yolda** aynı hash'i vermesini" istiyor.
Bu yüzden önce GPU'dan bağımsız, başsız doğrulanabilir sıra:
(1) draw stream yakalama → (2) GXP/USSE çözme → (3) yazılım referans rasterleyici + USSE
yorumlayıcı, kareleri PNG'ye → (4) USSE → SPIR-V ve Vulkan backend, referansla karşılaştırmalı.

**Dilim 1 (bitti): draw stream yakalama.**
- Yeni crate **`divax-gfx`**: `gxp` (Vita3K'nın `SceGxmProgram` düzeni: başlık, parametreler,
  varyings, birincil/ikincil USSE kodu, literaller) ve `stream` (API-nötr kare → sahne → çizim:
  renk/derinlik yüzeyi, yamalı köşe programı + öznitelik/akış düzeni, parça programı + çıkış
  biçimi + blend, köşe akışları, indeksler, varsayılan uniform tamponları, dokular, viewport/
  kırpma/cull/derinlik/poligon durumu). Birim testli.
- `divax-boot::capture` GXM çağrılarından akışı topluyor; kare sınırı görüntüleme kuyruğu.
  Viewport float'ları hard-float ABI ile s0–s5'ten. Doku nesnesi türünü, filtrelerini, adresleme
  kiplerini ve stride'ı tutacak biçimde yeniden düzenlendi.
- **`DIVAX_DUMP_FRAMES=1000 DIVAX_DUMP_DIR=…`**: kareyi JSON ve kullandığı her GXP'yi
  (`programs/<hash>.gxp` + ayrıştırılmış JSON) döküyor.
- **Gerçek oyundan ilk ölçüm (menü, kare 1000):** 4 sahne, 16 çizim — ekran dışı 1152×768 ve
  1024×544 hedeflere render, son işlem geçişleri, gösterilen 960×544 yüzeye alfa karışımlı son
  çizim. Koşu boyunca çizimde **kullanılan** 29 farklı GXP görüldü (hazırlananların
  sayısı için 3.9.1). Parametre adları okunuyor (`aPosition`, `aTexCoord`, `clearColor`,
  `program_lcl`…). "Menü" bir çıkarım (açılan ses dosyalarından); ekran henüz görülmedi.
  *Düzeltme:* bu maddede önce programların 2–6 komut olduğu yazıyordu; o, 4 programa bakılarak
  söylenmişti ve yanlıştı.
- Bulunan hata: aynı ifadede iki kez `gxm()` kilitlemek kilitlenmeye yol açıyordu.

### 3.9.1 USSE çözücü (2 Aralık 2026)

- **Kapsam ölçüldü:** oyun açılışta **3.410 shader programı** yamalıyor (156.073 komut; birincil
  kod 1–145 komut, ortanca 38). `DIVAX_DUMP_DIR` verilince hepsi `programs/`'a yazılıyor. 35
  kodlamadan 21'i kullanılıyor; en sık V16NMAD, VPCK, VMAD2.
- **`divax_gfx::usse`:** `raw` (Vita3K'nın 35 bit dizisi ve alan adları, betikle çıkarıldı),
  `decode` (banka, swizzle, maske, tür, yüklem, tekrar, VDUAL'ın iki yarısı), disassembler.
  Semantiği olmayan 14 kodlama (VTSTMSK, SOP2/3, I8/I16MAD, DEPTHF…) hata döndürüyor, tahmin yok.
  `divaxctl gxp --file x.gxp` disassemble, `--root dir` toplu denetim.
- **Sonuç:** 156.073 komutun hepsi çözülüyor. **Bağımsız ölçüt** GXP başlığı: derleyicinin
  bildirdiği PA/SA/geçici sayıları. 792.998 karşılaştırmada **0 aşım**; kullanım bildirilen sayıya
  PA'da 3.338, SA'da 3.294, geçicide 3.410 programda tam ulaşıyor (kalanlar incelenmedi).
- **Denetimin sınırı (kasıtlı bozma ile ölçüldü):** numara hatalarını (68.774 aşım) ve bazı swizzle
  hatalarını yakalıyor; **işlem tablosuna, VDUAL kaynak sırasına ve kullanılmayan banka kodlarına
  kör**. Bunlar yalnızca Vita3K'dan aktarıldı ve yürütmeyle (rasterleyici) sınanacak. Vita3K'nın
  kendi disassembler'ıyla karşılaştırma yapılmadı (derlemesi yok).
- Disassembly örneği beklenen yapıda: köşe programı `i0.xyz`'ye konumu alıp 4 tekrarlı `VDP` ile
  SA'daki matrisle çarparak `o0`'a yazıyor.

### 3.9.2 Yazılım referans rasterleyici: ilk görüntüler (2 Aralık 2026)

- **Anlık görüntü:** `DIVAX_DUMP_FRAMES` karesinin her çizimi okuduğu belleği de yazıyor (indeks,
  erişilen köşe aralığı, uniformlar, örneklenen dokuların üst düzeyi → `blobs/<hash>.bin`).
- **`divax_gfx`:** `texture` (U8×4, F16×4, BC1/2/3; doğrusal ve swizzle), `usse::exec` (yorumlayıcı),
  `usse::constants` (sabit bankası), `raster` (köşe getirme, w kırpma, perspektif-doğru
  interpolasyon, derinlik, blend, aynı karede çizilen yüzeyi doku olarak okuma; çok thread'li),
  `png`. **`divaxctl render --file frame_N.json --out dir`**.
- **Sonuç:** 15 karenin bütün çizimleri yürüyor; kare başına 0,3–0,7 s. Görülenler: "NOW LOADING",
  "Presented by SEGA", "Create System Data?" ve "Enable Autosaving?" kutuları, HDR/bloom'lu bir arka
  plan sahnesi. Yazılar, logo ve düzen gözle doğru. Gerçek donanım ya da Vita3K görüntüsüyle piksel
  karşılaştırması **yapılmadı**.
- *Düzeltme:* 3.8.2'deki "menülere ilerliyor" çıkarımı yanlıştı. Oyun ilk açılış sorularında;
  `DIVAX_PRESS` bunları onaylıyordu.
- **Sınananlar/sınanmayanlar:** VNMAD işlem tablosunu bozmak 16 yüzeyin 13'ünü değiştiriyor. VDUAL
  ikinci kaynağını bozmak PNG'lerde fark vermedi (PNG alfa taşımıyor): VDUAL sırası hâlâ sınanmamış.
- **Bilinen yaklaşımlar:** mip zinciri ve çoklu örnekleme küçültmesi yok (raporlanıyor); cull yönü
  ve küp dokular sınanmadı; türev (DSX/DSY), bileşen yüklemi ve bellek yazma hata veriyor.
- Bulunan kural: yazmaçtaki LDR kaydırması 0x10000'den sayılıyor (değişmezler 0x10390, 0x10280…).

Sıradaki dilim: oyun koşarken kareleri canlı göstermek (pencere) ve menü/3B sahnelerine ilerleyip
eksik biçimleri tamamlamak; sonra Vulkan.

### 3.9.3 Metal grafik düzeltmeleri, tam statik yeniden derleme, FPS ve çözünürlük ölçekleme

- **Metal grafik düzeltmeleri (`divax-gfx/src/msl.rs`, `divax-metal/src/renderer.rs`):**
  - `pf16` içinde `isnan` koruması ile `[-65504.0, 65504.0]` F16 aralığına sıkıştırma ve `fragment()`
    çıkışında sonlu-olmayan (`!isfinite`) değerleri sıfırlama eklendi; `scene 1`/`scene 2`
    bloom taşmalarının yol açtığı `#dcdcdc` yatay gri blok bozulmaları giderildi.
  - `Renderer::scene()` içinde o an çizilen renk yüzeyini (`desc.data`) yeniden örnekleyen
    çizimlerden önce Metal render geçişi bölündü (`encode_pass` / `samples_surface`); 8 karoluk
    bloom/DoF atlasının (`0xa3f20000`) bütün karoları dolduruldu. `frame_13500.json`,
    `frame_1500.json`, `12500.json`, `13000.json`, `14000.json` görsel olarak doğrulandı.
- **Yorumlayıcısız tam statik yeniden derleme (`divax-codegen`, `divax-cli`):**
  - `recomp::Module::weak_entries` ile güçlü girişlerin kapsadığı gövde içindeki sahte ikincil
    girişlerin (örn. `libc::memset` içindeki `0xe0014016`) fonksiyonu bölmesi engellendi;
    çakışan dallanmada `Emitter::new` beklenen adresi, `load_multiple` taban yazmaç geri
    yazması ve çağrı ötesi `c.cpsr` bayrak koruması eklendi.
  - `eboot` (18819) + `libc` (1588) + `libfios2` (561) = `20968` fonksiyon (`94.7 MiB` Rust)
    yorumlayıcısız derlenip çalıştırıldı (`[boot] 20968 derlenmiş fonksiyon, yorumlayıcı yok`);
    `frame_250.json` ve `frame_400.json` üzerinde GPU–yazılım farkı tüm 4 yüzeyde `0 piksel > 2 (%0.00)`.
- **Yamasız FPS kilidi açma ve iç çözünürlük ölçekleme (`divax-boot`, `divax-gfx`, `divax-metal`, `divax-cli`):**
  - `eboot` zamanlama döngüsü `sceDisplayGetRefreshRate() / 2.0` üzerinden `dt_scale`
    hesapladığından, `sceDisplayGetRefreshRate` hedef FPS'e göre `(fps as f32) * 2.0` (30 fps için
    `59.94005`, `0` sınırsız modda ölçülen EMA `fps * 2.0`) döndürecek şekilde güncellendi;
    `sceDisplayWaitVblankStartMulti` hedef periyoda göre bekliyor (`--fps`, varsayılan `60`).
  - `FragInfo { words, inv_scale }` + `Feed::Position` ölçeklemesi ve `Renderer::set_scale(1..=6)`
    ile `1×–6×` (`--scale <auto|1..6>`, pencere boyutuna göre Auto yeniden ölçekleme) ve
    `--vsync on|off` / `--no-vsync` eklendi.
  - Doğrulama: `frame_13500.json` `--scale 2` ile `1920×1088` (`0xa3f20000` `2304×1536`) temiz
    çizildi; statik yeniden derlenmiş ikilide `--fps 60` (`512 kare`, 12 s) ve `--fps 120`
    (`1024 kare`, 13 s) doğrulandı.

### 3.9.4 Eksik yüz hatası (tail-call CPSR) ve derin performans/bellek optimizasyonu

- **Eksik yüz hatasının kök nedeni ve çözümü (`divax-codegen/src/recomp.rs`):**
  - Home Room sahnesinde yorumlayıcı `54 çizim / toplam 42` (`60 / 43`) çıkarırken statik
    ikili `49 çizim / toplam 41` çıkarıyordu (yüz alt ağları ve `661db8ed7017b87b` çizilmiyordu).
  - Kök neden: `End::Leave` (tail call) ve dolaylı dallanmalarda (`Bx`/`Load{rd:PC}`/
    `Mov{rd:PC}`) bayrak canlılığı ve `c.cpsr` aktarımı yapılmıyordu (`g_81066686`, `g_811260d4`,
    `g_8134420c` girişte `c.cpsr` okuyordu). İki geçişli `flag_entries` canlılık yayılımı ve
    çıkış öncesi `nzcv(fn_, fz, fc, fv)` yazımı eklendi (`tail_call_flushes_flags_to_cpsr_for_flag_reading_entry`
    birim testi eklendi; çağrı ötesi bayrak sayısı `15 → 773`).
  - Doğrulama: Home Room statik ikili dökümü (`frame_16800.json`) `52 çizim / 30 program` olarak
    kaydedildi ve `1×`/`2×` Metal görsellerinde Miku'nun yüzü eksiksiz doğrulandı.
- **CPU, HLE ve canlı yakalama optimizasyonları (`divax-rt`, `divax-boot`, `divax-cli`):**
  - **Vblank sabitleme (`divax-boot/src/devices.rs`):** `display_wait_vblank_multi` içinde
    `LAST_VBLANK_TICK` / `next_vblank_tick` ile pencere aşımında (`> 8.33 ms`) 40 fps'e düşme
    hatası giderildi (`vblank_pacing_holds_target_cadence_when_frame_crosses_half_period` testi geçti).
  - **Yığın/PC yerel yüklemeleri (`divax-rt/src/fast.rs`, `recomp.rs`):** Yalnızca `SP` ve `PC`
    tabanlı okumalar için uçucu-olmayan `ld*_local` eklendi; üretilen çalışma alanında ev sahibi
    paketler (`divax-boot`, `divax-metal`, `divax-gfx`, `divax-cli`, `divax-audio`, `divax-core`)
    için `opt-level = 3` açıldı (konuk sandıklar 8 GB bellek sınırı için `opt-level = 2` kaldı).
  - **Sıfır ayırmalı HLE ve yakalama (`divax-boot/src/{gxm,capture}.rs`, `divax-rt/src/memory.rs`):**
    `set_uniform_data_f` içinde `Vec` ayırmaları kaldırıldı ve bitişik `F32` veriler için
    `GuestMemory::copy_within` hızlı yolu eklendi; `gxm::draw` tek kilit altında toplandı;
    `ContextState` sabit dizilere çevrildi; `capture::draw` boş karelerde erken dönüyor, büyük
    dokular/tamponlar adımlı `quick_hash` ve `128 MiB` LRU `kept_buffer` önbelleğini kullanıyor.
- **Metal GPU ve düşük donanım optimizasyonları (`divax-gfx`, `divax-metal`, `divax-cli`):**
  - `secondary_attributes` ikincil kod boşken `Machine::default()` kurmadan `fill_sa` çalıştırıyor.
  - `texture::unswizzle_bc`, `decode_rgba8` ve `decode_f16x4` eklendi; Metal `swiz == 0` ve
    `4×4` uyumlu dokularda donanımsal `BC1_RGBA`/`BC2_RGBA`/`BC3_RGBA` kullanılıyor.
  - `Renderer` içinde `IN_FLIGHT = 3`, ön-hesaplanmış `Parsed.sampler_units`/`cubes`, `256 MiB`
    LRU doku önbelleği, `64 MiB` kalıcı GPU `static_buffers` önbelleği, tek komut tamponlu
    `render_and_present` ve `--low-end` kipi (`128 MiB` doku / `32 MiB` tampon bütçesi, `1×` ölçek)
    eklendi; pencere başlığı güncellemesi `250 ms`'e kısıldı.
  - Doğrulama: `frame_13500.json` ilk kare `89 ms` (`1×`) / `112 ms` (`2×`), `frame_3000.json`
    `50 ms` (`1×`, `a3260000` fark `%0.20`), `frame_16800.json` `43 ms` (`1×`, `a3260000` fark
    `%0.22`) / `54 ms` (`2×`, `15.7 ms` sonra); statik ikili çalışma RSS'i `1471–1486 MiB`,
    `--fps 60` (`512 kare`) ve `--fps 120` (`1024 kare`) doğrulandı.

### 3.9.5 Düşük giriş/ses/ekran gecikmesi ve PlayStation düzenli gamepad desteği

- **Kilitsiz milisaniye-altı giriş (`divax-boot/src/devices.rs`):**
  - `SHORTEST_PRESS` (`250 ms` yapay basılı tutma) ve `Mutex<Pressed>` kaldırıldı; yerine kilitsiz
    atomik yükselen kenar mandallama (`KEY_DOWN`, `PAD_DOWN`, `PENDING_TAP`, `LAST_SAMPLED_FRAME`,
    `FRAME_TAP`) ve canlı analog çubuk paketi (`STICKS = [lx, ly, rx, ry]`, varsayılan
    `0x8080_8080`) kondu. Kısa dokunuşlar tek konuk karesi boyunca görünür kalır, tuş
    bırakmalar `0 ms` gecikmeyle bir sonraki örnekte temizlenir.
- **Ekran, canlı yakalama ve ses gecikmesi (`divax-metal`, `divax-cli`, `divax-audio`, `divax-boot`):**
  - `WindowLayer::attach` (`divax-metal/src/layer.rs`) içinde `setMaximumDrawableCount(2)` ile
    çift tamponlama açıldı (en fazla 1 kare önde bekletme).
  - `render_gpu()` içindeki fazladan döngü-öncesi `request_live()` kaldırıldı; `render()` ve
    `render_gpu()` kanaldaki birikmiş eski kareleri `try_recv()` ile atlayıp en güncel kareyi
    çiziyor (`divax-cli/src/window.rs`).
  - `AudioQueue` dilimleri `rate / 200 * frame` (`5 ms × 3 = 15 ms` halka) ve `audio_output`
    kuyruk sınırı sıfır kopyalı `mem.slice` ile `12.5 ms` (`freq / 80`) düzeyine indirildi.
- **PlayStation konumsal eşlemeli yerel Gamepad (`divax-core`, `divax-cli/src/gamepad.rs`):**
  - `GameController.framework` üzerinden kontrolcü bağlıyken `1000 Hz` (`1 ms`), boşta `100 ms`
    uykuyla tarama yapan `gamepad` iş parçacığı (`setShouldMonitorBackgroundEvents:YES` dahil)
    eklendi.
  - DualSense/DualShock ve Xbox kontrolcülerde fiziksel konum doğrudan PlayStation'a
    (Alt → Çarpı, Sağ → Daire, Sol → Kare, Üst → Üçgen), Nintendo Switch kontrolcülerde ise
    `b.circle` konumsal sürücü algılaması ile Nintendo etiketli düzende (`A↔B`, `X↔Y`)
    otomatik takas uygulanır; tetikler (`> 0.15`) ve omuz tuşları `L`/`R`, `Menu`/`Options` ise
    `Start`/`Select` olur; radyal ölü bölge + Vita Y ekseni tersleme uygulanır.
  - `--gamepad-layout <auto|ps|xbox|switch>`, `DIVAX_GAMEPAD_LAYOUT` ve `InputSettings.gamepad_layout`
    eklendi.
- **Doğrulama:** `cargo test --workspace --offline` (0 hata), `cargo clippy --offline --no-deps -p divax-cli -p divax-metal -p divax-audio -p divax-core -p divax-gfx -p divax-codegen -p divax-rt -- -D warnings` (0 uyarı), `/private/tmp/divax-recomp` (`GameController.framework` bağlı, `11.97 s`) artımlı derleme ve başsız `--fps 60 --gamepad-layout switch` (`512 kare`) doğrulandı.

### 3.9.6 Canlı 60 fps kilidi, görüntü bozulması ve VideoToolbox açılış videosu çözümü

- **Tam kare yakalama ve Metal tampon önbelleği (`divax-boot/src/capture.rs`, `divax-metal/src/renderer.rs`):**
  - `quick_hash` atlamalı parmak izi yerine %100 baytları tarayan `fast_hash64` eklendi; `draw_data` içinde kare-içi `r.cached` önbelleklemesi yalnızca dokularla sınırlandı (aynı kare içinde güncellenen GXM köşe/indeks/uniform halkalarının eski veriyle eşleşmesi engellendi).
  - `Renderer::blob` içinde `seen_static` iki aşamalı terfi eklendi; dinamik tek kullanımlık tamponlar `Arena` üzerinden akar, kalıcı `static_buffers` yalnızca en az iki kez görülen tamponları tutar.
- **30.1 fps yarı-hız kilidinin ve yanıp sönmenin giderilmesi (`divax-cli/src/window.rs`, `divax-metal/src/layer.rs`):**
  - `render()` ve `render_gpu()` döngüleri `request_live_min(2)` ile her zaman bir sonraki kareyi paralel kayıt altında tutar; `WindowLayer::set_vsync` `vsync` açıkken 3 çekilebilir tampon (`setMaximumDrawableCount(3)`), kapalıyken 2 tampon ayarlar.
  - Canlı teşhis için `DIVAX_LOG_FPS=1` ve `DIVAX_WINDOW_EVERY=<N>` eklendi.
- **Açılış videosu (`divax-gfx/src/texture.rs`, `divax-boot/src/video.rs`, `divax-boot/src/gxm.rs`, `hle.rs`):**
  - `texture.rs` içine `YUV420P2` (`0x90`, örn. `0x90003000`) ve `YUV420P3` (`0x91`) BT.601/BT.709 (`CSC0`/`CSC1`) çözücü eklendi.
  - `video.rs` içine macOS `VideoToolbox.framework` + `CoreMedia` + `CoreVideo` donanım H.264 çözücüsü (`VtDecoder`, Annex-B → AVCC, `kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange`) eklendi.
  - `gxm::transfer_copy` (`sceGxmTransferCopy`) uygulanarak çözülen video karelerinin GXM doku tamponlarına (`0xa4d15000`) aktarılması sağlandı.
- **Doğrulama:** `cargo test --workspace --offline` (0 hata), `cargo clippy --offline --no-deps -p divax-cli -p divax-metal -p divax-audio -p divax-core -p divax-gfx -p divax-codegen -p divax-rt -- -D warnings` (0 uyarı), `/private/tmp/divax-recomp` artımlı derleme (`8.51 s`, `VideoToolbox`/`CoreMedia`/`CoreVideo`/`GameController` bağlı) ve gerçek macOS `screencapture` ile `--window --fps 60 --scale 2` altında açılış videosu + başlık ekranı **59.5–60.6 fps** hızında, bozulmasız ve tam renkli olarak doğrulandı.

### 3.9.7 Film takılması: oynatıcının 16.667 ms kapısı

- **Sıra:** Açılış filmi `I P B P B …` (B-kareli). VideoToolbox resimleri çözüm sırasıyla verir;
  `avc_order.rs` POC (tip 0) ile gösterim sırasına dizer (2 resim tutar).
- **Kök neden:** Oyunun film oynatıcısının kendi saati yok. `0x81289400` her karede bir sonraki
  resmi alır, ancak `[obj+0x58] − [obj+0x60] < 16 667 000 ns` ise almaz. Bu iki değer, `set_time`
  (`0x81289692`) üzerinden ardışık iki karenin `sceKernelGetProcessTimeWide` × 1000 zamanıdır.
  Oyunun kendi 30 fps'inde kapı hep açıktır (1 resim/kare). 60'ta aralık ±0.2 ms titrer ve yarısı
  rastgele geçer (takılma); 60'ın üstünde hiç geçmez (film donar).
- **Çözüm (oyun koduna dokunmadan), `devices.rs`:**
  - `align_movie_frame`, `sceGxmDisplayQueueAddEntry` içinden çağrılır ve son 250 ms'de resim
    çözüldüyse kareleri her film resmine (33.37 ms) böler.
  - Her resimde ilk kareden önceki aralık 17.37 ms, diğerleri `16 ms / (n−1)`. Kapı resim başına
    tam bir kez açılır, eşik iki yandan da ~0.7 ms payla aşılır.
  - Ortalama hız hedefle aynıdır: 60 → 2, 120 → 4, sınırsız (240) → 8 kare/resim.
- **Hassas bekleme:** Görüntüleme kuyruğu yoklaması (`sleep(200 µs)`) yerine Condvar kullanılıyor.
  Kare bekleyen iş parçacığı user-interactive QoS'a alınıyor. Bekleme, time-constraint politikasıyla
  `mach_wait_until` üzerinden yapılıyor. Varsayılan QoS'ta macOS uykuları 7 ms'ye kadar uzatıyordu.
- **Ölçüm:** Film boyunca oyun 60.0 / 120.0 / 239.2 fps çalıştı. Resim aralıkları her üç ayarda
  32–35 ms; kapı geçişleri 60'ta 321/649, 120'de 411/1663.
- **Hata ayıklama:** `DIVAX_TRACE_VIDEO=1` (`[video]`, `[vblank]`, `[kare]`);
  `DIVAX_WATCH=0xADDR DIVAX_WATCH_ALL=1` her dolaylı çağrıyı zaman, LR, r0–r3 ve iş parçacığıyla
  yazar.

## 4. Aşamalar ve kilometre taşları

Her M maddesi: çıktı + kabul kriteri + tahmini büyüklük (S/M/L/XL).

### M0 — İskelet (S)
Workspace, `divax-core` ayar modeli, Slint ana penceresi (boş ekranlar arası gezinme), CI
(`fmt`, `clippy`, `test` × 3 OS), `divax-cli --help`.
**Kabul:** `cargo build --release` üç platformda geçer; uygulama açılır, Ayarlar ekranı TOML yazıp
okur.

### M1 — Paket ve lisans çözme (L)
`divax-container`: PKG başlığı, PFS katmanı, SELF başlığı ve blok çözme, SFO okuma, RIF'ten
`work.bin` ile içerik anahtarı türetme. Bellek eşlemeli okuma, 2.5 GB paket için tepe RSS < 300 MB.
**Kabul:** `divax-cli verify --pkg … --license work.bin` paketi doğrular; `decrypt` komutu
`eboot.bin` dahil uygulama ağacını ve `sce_sys/` içeriğini üretir; SFO'dan başlık/TITLE_ID okunur.

### M2 — Yükleme ve analiz (L)
*Durum: tamamlandı (3.6 ve 3.6.1).*
ELF/PRX ayrıştırma, segment haritalama, SCE modül bilgisi, NID tablosu (VitaSDK NID verisinden
üretilir, tablo repoda metin olarak tutulur), import/export çözümü. `divax-analyze`: export'lar,
doğrudan dallar, kod işaretçileri, jump table'lar ve prologue taraması ile fonksiyon keşfi;
ulaşılamayan kod için seed dosyası.
**Kabul:** `PCSB01007` için keşfedilen fonksiyon sayısı raporlanır; keşfedilen tüm çağrı hedefleri
ya bir fonksiyona ya da bilinen bir import'a çözülür (çözülemeyenler listelenir).

### M3 — ARMv7/Thumb-2 → Rust (XL) · *sürüyor, bkz. 3.7*
`divax-codegen`: tam ARMv7 + Thumb-2 komut seti, flag semantiği, VFP (yuvarlama modları) ve NEON
şeritleri. Üretim: fonksiyon başına `unsafe fn`, blok bazlı `match` yerine düz `loop`+`match`
(state machine yerine doğrudan dallanma). `Cpu` yapısı `divax-rt` içinde.
**Kabul:** golden test: rastgele üretilmiş 10⁵ komut dizisi, referans yorumlayıcı ile bit-bit aynı
(flag'ler, doygun aritmetik, kaydırma, NEON lane'leri dahil). `hello` guest crate: `sceKernelPrintf`
ile ekrana yazı yazıp çıkıyor.

### M4 — Çekirdek ve dosya sistemi (XL)
`divax-rt`: thread'ler (her guest thread = bir host thread), mutex/cond/semaphore/event flag
Vita'nın hata kodlarıyla, memory block'lar, overlay tablosu, `SceLibc` ve `SceFios2` host katmanı,
`sceSaveData` (legacy ve yeni), saat/timer syscall'ları.
**Kabul:** çok thread'li sentetik test programı Vita semantiğiyle çalışır (yarış ve öncelik
testleri); oyun `eboot.bin`'in init yolunu tamamlayıp ilk kareyi talep eder (grafik stub ile).

### M5 — Vulkan + KosmicKrisp + pacing (L)
`divax-gfx-vk`: instance/device seçimi, KosmicKrisp ICD'yi macOS'te otomatik seçme, swapchain,
render pass'ler, fence/timeline semaphore, 60 Hz pacing, FPS overlay, ölçekleme (integer scale +
linear upscale).
**Kabul:** macOS'te `vulkaninfo` eşdeğeri bilgisi uygulama içinden raporlanır (sürücü =
KosmicKrisp, Vulkan 1.4); boş sahne 1080p'de 60 fps sabit; Windows/Linux'ta aynı binary yolu
sistem Vulkan'ı ile çalışır.

### M6 — GXM ve shader hattı (XL)
`divax-gfx`: libgxm fonksiyonlarının host implementasyonu, state yakalama (program, vertex layout,
doku, blend, depth/stencil), API-nötr draw stream, USSE → SPIR-V çevirisi, shader cache, render
target view'ları (depth'i doku olarak okuma vb.), FBO resolve.
**Kabul:** oyunun ilk sahnesi (menü) doğru çizilir; shader golden testleri geçer; kayıtlı bir
draw stream Vulkan ve referans yolda aynı hash'i verir.

### M7 — Ses ve giriş (L)
`divax-audio`: NGS motoru, ATRAC9 çözme, sample-rate politikası, buffer underrun koruması.
`divax-input`: gamepad (SDL yerine doğrudan HID/GameController/Win32/XInput), klavye, fare→dokunmatik
çift panel, titreşim.
**Kabul:** menü müziği ve ritim sesleri senkron çalar (ses-saati drift < 5 ms/dk); tüm Vita tuşları
eşlenir; ritim oynanışında input gecikmesi ölçülür ve raporlanır.

### M8 — Rehberli recompile penceresi (M)
Slint modal: aşama listesi, her aşamada canlı ilerleme yüzdesi ve son log satırı, tikler, hata
durumunda kırmızı aşama + log paneli. Bileşen indirme ekranı (ilk açılış) aynı bileşenlerle.
Başarıda **"Tamamlandı"** → 3 saniye geri sayım → pencere kapanır → oyun açılır. İndirme ve
recompile arka planda çalışır, GUI donmaz (worker thread + kanal).
**Kabul:** uçtan uca: dosya seç → sürüm seç → recompile → 8 aşama tiklenir → Tamamlandı → 3 sn →
oyun penceresi. İptal butonu yarım kalan işi temizler.

**Durum (2026-12-03):** başlatıcı yazıldı (`crates/divax-ui`, `divaxctl install`). PKG kimliği
anahtarsız okunur (`pkg::identify`), yalnızca EP… / PCSB01007 / 1.00 kabul edilir
(`divax_core::game::check_identity`); lisans içerik kimliği eşleşmeli, anahtar dosyası
kullanıcıdan gelir. Kurulum 7 aşamayı `@stage/@progress` satırlarıyla bildirir, başlatıcı tek
ilerleme çubuğu ve aşama listesi çizer; iptal işlem grubunu (cargo dahil) durdurur. Başarıda
`install.toml` yazılır, derleme ağacı silinir, kaynaklar `--rebuild` için kalır.

### M9 — Save yönetimi (M)
Yedekleme/geri yükleme/silme/import/export, otomatik snapshot + saklama politikası, hash doğrulama,
atomik geri yükleme, liste görünümü (tarih, oyun süresi, slot sayısı).
**Kabul:** bir save yedeklenir, oyun içinde değiştirilir, geri yüklenir ve oyun eski duruma döner;
bozulmuş arşiv reddedilir; eşzamanlı iki yedek çakışmaz.

**Durum (2026-12-03):** `divax_core::game` — yedek (`backups/PCSB01007/<unix>`; en yeni
`keep_recent` kadar), oyundan çıkışta otomatik yedek, geri yükleme öncesi mevcut kayıtların
yedeği, kaldırma (isteğe bağlı kayıtlarla). Hash doğrulama ve import/export henüz yok.

### M10 — Windows/Linux paritesi ve paketleme (L)
`x86_64` hedefleri, platform backend'leri, `.app`/`MSIX`/`AppImage` paketleri, imzalama notları,
3 OS CI matrisi, `VK_ICD_FILENAMES` fallback'i.
**Kabul:** üç platformda aynı commit'ten üretilen binary'ler aynı paketi açıp aynı sahneyi çizer.

### M11 — 60 fps performans geçişi (L)
Ölçüm: kare süresi histogramı, en pahalı 20 guest fonksiyonu (sample profiler), GPU geçiş süreleri.
Optimizasyonlar: `Cpu` alanlarının register'a taşınması, sık çağrılan guest fonksiyonların
`#[inline(always)]` işaretlenmesi, sabit adresli bellek erişimlerinin doğrudan offset'e çevrilmesi,
shader cache'in diskte tutulması, dinamik çözünürlük.
**Kabul:** `Auto` çözünürlükte 10 dakikalık ritim oynanışında ortalama ≥ 59 fps, %1 low ≥ 50 fps
(macOS M-serisi referans makinede ölçülür ve raporlanır).

---

## 5. Riskler

| # | Risk | Etki | Azaltma |
|---|---|---|---|
| R1 | Kod üretimi doğruluğu (Thumb-2/VFP/NEON) | Oyunda sessiz bozulma | Bit-bit golden testler; referans yorumlayıcı; tek komut izole testi |
| R2 | libgxm host implementasyonunun eksik kalması | Siyah ekran / bozuk çizim | Aşamalı: state dump → draw stream doğrulama → görsel diff; Vita3K gözlemi referans |
| R3 | rustc'in 50–100 bin fonksiyonu yavaş derlemesi | Recompile süresi dakikalarca | Modül başına ayrı crate + paralel `cargo build`; yalnızca değişen modülü derleme; ilerleme çubuğu |
| R4 | KosmicKrisp/Metal 4 kısıtları (working set, MSL derleyici bug'ları) | Çökme, yavaşlık | Resmî workaround setini uygula (working set %95 sınırı); sürücü sürümünü sabitle; `Auto` ölçek üst sınırı |
| R5 | 60 fps hedefi (orijinal 30 Hz mantık) | Titreme | Tek saatten beslenen pacing; ses-saat drift ölçümü; frame-time histogramı |
| R6 | Save formatı/şifreleme farklılıkları | Yedek geri yüklenemez | Hash doğrulamalı arşiv; geri yükleme öncesi otomatik snapshot; ham dizin export |
| R7 | Yasal sınır | Proje riski | Repoda hiçbir oyun/firmware/anahtar yok; anahtarlar yalnızca kullanıcı dosyalarından bellekte |
| R8 | Üç platformda tek kod yolu | Bakım yükü | Platform farkı yalnızca `platform` ve `gfx-vk` crate'lerinde; CI matrisi zorunlu |

---

## 6. Onay istenen kararlar

1. **libgxm stratejisi:** (B) host-side GXM — **onaylandı (2 Aralık 2026)**. (A) firmware'dan derleme sonraya bırakıldı.
2. **Proje adı ve klasör:** `divax/` klasörü, ürün adı **DivaX Native**, ikili adı `divax`.
3. **Lisans:** GPL-2.0-or-later (Vita3K ve Nativ ile uyumlu).
4. **Rust sürümü:** mevcut `1.99.1` sabitlenir; MSRV 1.85 (edition 2024).
5. **İlk hedef sırası:** macOS arm64 önce (M0–M9), Windows/Linux paritesi M10'da. Alternatif:
   Windows/Linux'u M3'ten itibaren paralel götürmek (daha yavaş ilk sonuç, daha az sürpriz).

Onay gelirse M0 ile başlanır; her M sonunda çalıştırılabilir bir çıktı ve ölçüm raporu teslim edilir.
