# Sohbet Düzeni: Eşit Izgara + Odak & Şerit

Prototip: OpenDesign `warp-suite-v3` · `tile-concepts.html` · Version 13.
Bu belge, prototipin arkasındaki kararları ve `warp-agent` tarafında uygulanacak
sözleşmeyi kaydeder.

## Problem Statement

**HMW:** Pencere daraldığında sohbetleri alt alta düşürmeyen, kullanıcının
Ayarlar'dan seçebildiği iki sohbet düzeni (Eşit Izgara / Odak + Şerit) nasıl
kurulur — varsayılan Eşit Izgara kalacak şekilde?

Bugünkü davranış: `tile_columns` kolon sayısını **genişlikten** türetiyor
(`(grid_width - gap) / (min_track + gap)`), bu yüzden dar pencerede `1`e
düşüyor ve karolar alt alta yığılıyor. `MIN_TRACK_WIDTH = 560 + 12`, yani
1160 px'lik bir grid'de bile 2 kolon sığmıyor.

## Recommended Direction

**Kolon sayısı sohbet sayısından gelir, genişlikten değil.**

| Açık sohbet | Kolon | Izgara |
|---|---|---|
| 1 | 1 | 1×1 |
| 2–4 | 2 | 2×1, 2×2 |
| 5–9 | 3 | 3×2, 3×3 |
| 10+ | 4 | 4×n |

Track ölçüsü `repeat(cols, minmax(0, 1fr))`. Pencere daraldığında karo incelir
ve chrome'unu bırakır (`Full → Compact → Tight → Narrow`), kolon eksilmez.
Boş göz kesikli "yeni sohbet" hücresine dönüşür; hiçbir karo genişletilmez.

**Odak + Şerit** tek sohbeti öne alır, kalanları sağdaki şeritte tutar. Şerit
dört basamakta daralır ve hiçbir genişlikte alt satıra taşmaz:

| Pencere | Şerit | Kart içeriği |
|---|---|---|
| ≥ 1080 | 288 px | başlık + çalışma alanı + 2 satır önizleme + yaş |
| 1080–900 | 224 px | tek satır önizleme |
| 900–760 | 180 px | başlık + durum ikonu |
| < 760 | 60 px | 40 px durum rozeti (başlık `title` olarak kalır) |

Odak sütunu `max-width: 700px` okuma ölçüsünü korur; şerit daraldıkça yalnız
yer bırakır, metin ölçüsü değişmez.

**Seçim yüzeyi:** yalnız Ayarlar → Görünüm kartı, tek alan:
`Appearance.chat_layout = "grid" | "focus_strip"`, varsayılan `"grid"`.
Yeni pencereler bu düzeni açar; açık sohbetler korunur, yalnız yerleşim değişir.

## Key Assumptions to Validate

- [x] **Dar karo hâlâ kullanılabilir.** `TileDensity::Narrow` (< 350 px) kapatma
      düğmesini başlığa bırakır, composer'ı 30 px'e indirir, pill'leri ikona
      çevirir. 560 px pencerede 9 sohbet 167 px karo ile çiziliyor ve
      composer/transkript okunuyor — gerçek pencerede doğrulandı.
- [ ] **3×3 gerçekten tercih edilir.** 5–9 sohbette 3 kolon mu, 2 kolonda
      sayfalama mı? → kullanıcıya iki varyant gösterilip karşılaştırılmalı.
- [ ] **60 px durum rayı anlaşılır.** Rozet yeterli mi, yoksa şerit o noktada
      tamamen gizlenmeli mi? → ilk kullanımda gözlenmeli (başlık artık
      çizilmiyor, taşma yok).
- [x] **Odak değişimi bedava.** Geçiş aynı `TileView` entity'lerini taşıyor;
      `tests/stage_layout_probe.rs::switching_the_layout_moves_the_same_chats`
      her sohbetin geçişten sonra hâlâ çizildiğini doğruluyor.

## MVP Scope

**Prototip (bu turda teslim edildi).** OpenDesign `tile-concepts.html`
Version 13: canlı laboratuvar (ayarlar kartı, pencere genişliği kaydırıcısı,
1/2/3/4/6/9 sohbet), iki görünümün referans örnekleri, genişlik merdivenleri ve
karar tablosu. Chromium ile 640/900/1100/1500/1600 px viewport'larda; 1–9 sohbet
× 560/700/980/1320 px pencere kombinasyonlarında kolon sayısı doğrulandı, yatay
taşma ve konsol hatası yok.

**Uygulama (teslim edildi).**
1. `Store::tile_columns()` artık **parametresiz** ve yalnız sohbet sayısına
   bakar: `1 / 2–4 → 2 / 5–9 → 3 / 10+ → 4`. `MIN_TRACK_WIDTH` kaldırıldı;
   `GRID_GAP` yalnız banner/stage içi boşluk olarak kaldı.
2. `TileDensity` dört basamak: `Full ≥ 560 / Compact 440–559 / Tight 350–439 /
   Narrow < 350`. Aynı basamak grid karosuna da odak panesine de uygulanır,
   `TileDensity::STEPS` yayınlandı.
3. `Appearance.chat_layout = "grid" | "focus_strip"` (`ChatLayout`), varsayılan
   `Grid`. Ayarlar → Görünüm'de "Chat layout" segmenti `commit_settings`
   üzerinden anında kaydediyor; eski `settings.json` anahtar olmadan da
   yükleniyor (`#[serde(default)]`).
4. Odak + Şerit: `render_focus_strip` — odak panesi + `STRIP_TIERS`
   (`288 / 224 / 180 / 60`), kırılımlar `1080 / 900 / 760`. Şerit bir sütun;
   hiçbir genişlikte alt satıra inmiyor, durum rayında başlık çizmiyor.
5. Geçiş aynı `TileView` entity'lerini taşır: sohbet kapanmıyor, yeniden
   açılmıyor; scroll konumu ve composer durumu korunuyor.

**Probe'lar.** `tests/grid_columns_probe.rs` kuralı pinliyor (8 test:
basamaklar, genişlikten bağımsızlık, eski çökme genişlikleri, görünür sohbet
sayımı, yoğunluk merdiveni, şerit basamakları, ayar round-trip'i, odak
hedefleme). `tests/stage_layout_probe.rs` **çizimi** pinliyor (4 test: dokuz
sohbet her genişlikte 3×3, iki sohbet tek satır, şerit odak panesinin yanında
ve yayınlanmış basamakta, geçiş aynı sohbetleri taşıyor). Paket: 342 test
geçiyor, `cargo fmt --check` temiz.

## Not Doing (and Why)

- **Titlebar'a hızlı geçiş düğmesi** — kullanıcı yalnız Ayarlar kartını seçti;
  ikinci bir yüzey aynı durumu iki yerden yönetmek demek.
- **Bölmeli Tuval (konsept 3)** — prototipten çıkarıldı; iki görünüm yeterli,
  üçüncüsü bakım yükü ve belirsiz değer getirir.
- **Sürükleyerek yeniden boyutlandırma** — Odak + Şerit'te şerit genişliği
  basamaklı; serbest sürükleme hem durum hem test yüzeyi büyütür.
- **Pencere genişliğine göre kolon** — reddedilen davranışın ta kendisi.
- **5+ sohbette sayfalama** — 10+ sohbette 4 kolon; sayfalama gezinme ekler.
- **Şeritte son mesajın canlı akışı** — önizleme son tamamlanan satırı taşır,
  streaming metni şeritte akmaz (yeniden çizim maliyeti).

## Open Questions (uygulamada açık kalanlar)

- **10+ sohbette 4 kolon** uygulandı; 4'ten sonrası satır ekliyor. Gerçek
  kullanımda 12+ sohbette dizüstü ekranında karo okunabilir kalıyor mu?
- **Şerit sırası** şu an `open_tiles` sırası (açılış sırası). "Önce bekleyenler"
  istenirse `strip_state`'e göre sıralama tek yerde eklenir.
- **60 px durum rayında yeni sohbet girişi** yok: ray yalnız rozet taşıyor,
  yeni sohbet için liste başlığındaki `+` kullanılıyor.
- **Şerit son mesaj önizlemesi** `ChatTile::last_line` ile son metin satırını
  taşıyor; streaming sırasında şerit yeniden çizilmiyor (yalnız karo rev'i
  tetikliyor).
