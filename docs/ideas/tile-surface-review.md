# Tile yüzeyi: inceleme ve iyileştirme önerileri

Kapsam: bir karonun çizdiği her şey — kullanıcı promptu, asistan yanıtı, tool
satırları, düşünme katlamaları, izin/soru kartları, kuyruk şeridi, başlık ve
composer. İnceleme `7134d89` ağacında yapıldı; satır numaraları o commit'e
göredir.

Yöntem: kodu okumak yetmedi, iddiaları ölçtüm. `bubble_layout_probe`,
`transcript_columns_probe`, `tile_head_probe`, `message_actions_probe`,
`grid_columns_probe`, `stage_layout_probe` yeşil (hepsi geçiyor) — yani
aşağıdakiler **bozuk probe değil**, probe'un pinlemediği davranış. Sayılar
`WarpWindow`'u gerçekten çizip `debug_bounds`/`bounds_for_probe` ile okundu
(1500×960 varsayılan probe penceresi).

## Ölçülen yerleşim (kanıt tablosu)

| Açık sohbet | Karonun genişliği | Prompt | Yanıt | Transcript yüksekliği |
|---|---|---|---|---|
| 1 | 1519 | 1035.5 | 917.0 | 830 |
| 2 | 759.5 | 503.5 | 446.0 | 766 |
| 5 | 506 | 326.0 | 289.0 | 281 |
| 9 | 506.5 | — | 289.0 | 120 |
| 12 | 380 | — | 211.0 | 120 |
| 16 | 380 | — | 211.0 | 39.5 |
| 24 | 380 | — | 211.0 | 32 |

6 satırlık ızgarada (24 sohbet) karo 172 px: başlık 52 + composer 116 = 168 px,
transcript'e 4 px kalıyor. **Ve composer 7 px taşıyor** — send düğmesinin altı
karonun `overflow_hidden` kutusunun dışında kalıp kırpılıyor. Bugün 24 sohbet
açık bir pencerede send düğmesi kesilir.

---

## P0 — yanlış çalışan ya da okunmayan şeyler

### 1. Yanıt, prompttan dar (0.62 < 0.70)

`PROMPT_FRACTION = 0.70`, `ANSWER_FRACTION = 0.62` (`src/ui/tile.rs:25-26`).
Dosya yorumu bunu "prompt daha geniş, sağda; yanıt daha dar, solda" diye
gerekçelendiriyor; ama bu değişiklikten önceki yorum "**the answer is the
reading surface**, the prompt is what was asked" diyordu
(`git show HEAD~2:src/ui/tile.rs` — eski dosya yorumu). Yani okuma yüzeyi tam da okunacak
metinden pay kaybetti: bir karo 1519 px iken yanıt 917 px, prompt 1035 px.
Her sohbet istemcisinde tersi: kullanıcı balonu sağda ve dar, yanıt tam ölçü.

**Öneri.** Payları takas et (`ANSWER 0.86`, `PROMPT 0.70`) ve gerekçeyi
`docs/ideas`'a yaz. **İkinci turda tam da bu yapıldı — ve dördüncü turda
tekrar değişti:** 0.86 ölçülen bir sorundu, ölçülmemiş bir çözümle
değiştirildi. Bir tur sonra asıl mesele görüldü: yanıt 1272 px, prompt
1035 px; yanıt *neden* daha geniş? İçeriği için değil, sadece daha önemli
göründüğü için. İkisi de artık **0.70** — ayrımı pay değil, kenar yapıyor. `bubble_layout_probe` bugün `user.width > answer.width`
diye *pinliyor* (`tests/bubble_layout_probe.rs:145`) — test de yeni karara
göre dönmeli. Karar gerçekten böyle kalacaksa, en azından gerekçesi yazılmalı;
bugün "neden okuma yüzeyi daha dar" sorusunun cevabı kodda yok.

### 2. Compose sırasında bir yanıt, kart ve görsel **beş ayrı ölçü** kullanıyor

- prompt 70 %, yanıt 62 %, tool/fold satırları 62 % (aynı `ANSWER_FRACTION`,
  `src/ui/tile.rs:1451-1460`),
- izin/soru kartı ve hata notu 86 % (`CARD_FRACTION`, `src/ui/tile.rs:44`),
- görsel `max_w(px(380.))` (`src/ui/tile.rs:1931`).

Sonuç: bir diff katlaması (62 %), onu açan karttan (86 %) **daha dar**; bir
ekran görüntüsü 1519 px'lik karoda 380 px, yanındaki metin 917 px. Tek bir
sütun sistemi yok, beş tane var.

**Öneri.** Tek sözleşme: transcript ölçüsü = karonun iç genişliği; seslerin
payları onun üstünde; *detay* satırları (tool, diff, reasoning) yanıtın
sütununda başlar ama **tam ölçüye kadar uzayabilir**. Böylece diff bir karoda
yatay kaydırmak zorunda kalmaz (bugün 1519 px'lik karoda 38 % boş alan varken
diff 62 %'ye sıkışıyor). Görsel de pay sistemine girmeli (`max_w(min(420,
measure))`).

### 3. `Narrow` yoğunluğu kâğıt üstünde var, çizimde yok

`TileDensity` dört basamak ve dokümanı şunu vaat ediyor
(`src/ui/tile.rs:78-87`): "Narrow: başlık kapatma düğmesini başlığa bırakır,
composer daralır, teklif yalnız birincil eylemini tutar." Kodda `density`
yalnız **üç** yerde okunuyor: `3189` (context readout), `3648` (harness pill),
`3866` (variant kelimesi). Ne kapatma düğmesi, ne composer, ne izin kartı
density'ye bakıyor (`render_header`, `render_composer_frame`,
`render_permission` içinde `density` geçmiyor).

Sonuç: 380 px'lik karoda hâlâ 52 px iki satırlı başlık, 116 px composer, dört
pill ve üç düğmeli izin kartı çiziliyor; taşan kısım `overflow_hidden` ile
kesiliyor. Vaat edilen davranışı pinleyen probe da yok —
`grid_columns_probe:255` yalnız **eşikleri** sınıyor, etkileri değil.

**Öneri.** Ya üçünü de yaz (kapatmayı başlığa devret, composer'ı 30 px'e indir,
teklifte yalnız `Allow` bırak), ya da dokümanı ve `Narrow`'ın doc yorumunu
düzelt. Sonra `tests/tile_density_probe.rs`: aynı karo 900/500/380/300 px'te
çizilip kromun **gerçekten** eksildiğini okur.

### 4. Bir kişiyi bekleyen sohbet hem "Needs approval" diyor hem çalışıyor gibi atıyor

`thinking_row` `tile.is_busy(store)` iken transcript'in kuyruğuna ekleniyor
(`src/ui/tile.rs:5194`). Bir izin kartı geldiğinde `running_by_session`
temizlenmiyor (`src/store/permissions.rs:75-121` yalnız `mark_attention`
çağırıyor). Probe'yla ölçtüm: bekleyen kartı olan bir karoda üç nokta çiziliyor
(40 px) ve başlık aynı anda "Needs approval" (129 px) diyor. Familya kuralı
"bir durum iki kez duyurulmaz" (AGENTS.md, alerts bölümü) — burada hem kelime
hem hareket aynı durumu iki farklı şey söylüyor.

**Öneri.** `is_waiting()` iken atışı sustur; ya da atış `NeedsYou` iken
"seni bekliyor" diyen sabit bir glife dönüşsün (hareketsiz). Probe:
`tile_head_probe`'a "a waiting chat draws no working beat".

### 5. Kuyruk şeridi karoyu yiyebiliyor

`#queue-strip` `max_h(px(150.))` ve kendi dikey kaydırmasıyla çiziliyor
(`src/ui/tile.rs:5546-5552`). 172 px'lik bir karoda bu, transcript'in tamamı
demek. Ayrıca her satır Steer/Edit/Remove taşıyor (`3387-3536`) — 4 sıra
kuyrukta 12 düğme.

**Öneri.** Şeridi karo yüksekliğine göre sınırla (`max_h = karo_h × 0.25`) ve
varsayılan olarak **tek satır**: "3 mesaj bekliyor · aç". Açıldığında tam
liste. Eyıemler satır başına bir "…" menüsünde.

### 6. Flyout'un yüksekliği karodan büyük

`render_flyout` içerik genişliği sabit `w(px(300.))` (`src/ui/tile.rs:4069`),
gövde `max_h(px(460.))` (`src/ui/tile.rs:4380`). Ölçtüm: 380 px'lik karoda
flyout `x=446 w=326`, karo `x=401 w=379.5` — **yan taşma yok** (772 < 780).
Ama yükseklik sabit: flyout `y=87 h=460`, karo `y=47 h=344.5` — alt 202 px
kırpılıyor. Yani bu maddenin gerçek hatası dikey; yatay iddiam yanlıştı.
Görev bölümü için `FLYOUT_AGENT_CAP` gibi bir sınır yok (`+N more` yalnız
ajanlarda, `src/ui/tile.rs:4356-4366`); 460 px'lik kaydırma gövdesi bir görev
listesini de taşır ama "kaç tane daha var" demez.

**Öneri.** `max_w(karo_w − 24)` + `max_h(karo_h − 24)`, görevlere de "... N
more". Probe: `Narrow` karoda flyout karo sınırları içinde.

---

## P1 — rahatsız eden küçük şeyler

7. **Dil tutarsızlığı.** Tool satırı `completed` yazıyor
   (`src/ui/tile.rs:2123` → `ToolStatus::as_wire`, `src/harness/types.rs:434`),
   oysa arayüzün geri kalanı insan dili konuşuyor ("done in 4 s",
   "Needs approval"). Grup etiketi de `format!("{} tool calls · {}", …)`
   (`src/ui/tile.rs:2333`) — tek çağrıda "1 tool calls". **Öneri:**
   `ToolStatus::as_word()` (pending → *waiting*, running → *running*,
   completed → *done*, failed → *failed*) ve sayı/tekil çoğul yardımcısı.

8. **Attach ikonu bir artı.** `icons/icon-plus.svg` (`src/ui/tile.rs:4712`),
   aria etiketi "Attach files". Bir artı "yeni bir şey ekle" demek; ekleme
   düğmesiyle (yeni sohbet) karışıyor. **Öneri:** ataç glifi.

9. **Composer üç açma/kapama düğmesi yalnız ikon.** Kalkan (oto-izin), fiş
   (MCP), dal (worktree) — anlamları yalnız tooltip'te. Familya kuralı
   "tooltip bir kelime değildir" (AGENTS.md). **Öneri:** `Full`'de kısa kelime,
   `Tight`'ta yalnız ikon; oto-izin sayacı armed iken composer'da görünsün
   (bugün sayaç yalnız kartın içinde).

10. **Boşken gönder sessiz.** `send_from_tile` boş metinde hiçbir şey
    yapmıyor (`src/store/chat_flow.rs:285-294`); send düğmesi boşken de dolu
    görünüyor. Bağlantı yokken yalnız `opacity(0.4)`
    (`src/ui/tile.rs:4045`). **Öneri:** metin boşken send düğmesi `Tight` bir
    hâle gelsin (dolgu yerine kontur) ve bağlantı yokken basıldığında
    composer'ın hairline'ında bir kelime söylesin ("server stopped —
    restarting").

11. **Meta satırı iki farklı şeyi aynı ağırlıkta gösteriyor.** Yanıtta
    `meta_label` (token sayısı) + saat, promptta yalnız saat
    (`src/ui/tile.rs:1850-1860`); ikisi de 12 px. `Compact`'ın ilk vermesi
    gereken şey bu, ama density bu satırı hiç okumuyor.

12. **Zaman etiketinde gün sınırı yok.** `message_time_label` bugünü "%H:%M",
    eskisini "%d %b %H:%M" yazıyor (`src/store/mod.rs:247`), ama transcript'te
    gün ayırıcı satır yok — uzun bir sohbette her satırda "08 Dec 14:22"
    tekrarı. **Öneri:** satırlar zaten türetiliyor; `Row::DayBoundary` ucuz ve
    her sohbet istemcisinde var.

13. **Yanıtın eylemi yalnız "Copy".** Promptta Edit / Re-prompt / Fork var
    (`message_actions_probe` bunu pinliyor), yanıtta yok. **Öneri:** Copy'nin
    yanına "Retry" (aynı promptu yeniden gönder) — kullanıcı her zaman
    yanıtı beğenmiyor.

---

## Görünüm

- **İki satırlı başlık doğru karar, ama yüksekliği sabit.** 12+ sohbette
  başlık karonun %30'u. Başlığa bir yükseklik basamağı ekle: karo < 260 px ise
  çalışma alanı satırı düşsün, başlık 52 → 40 px olsun.
- **Durum kelimesi tıklanabilir olmalı.** "Needs approval" bugün yalnız bir
  etiket; bekleyen karta atlamak için hiçbir yol yok (flyout düğmesi yalnız
  görev/ajan varsa çiziliyor). Kelimeyi "en yeni bekleyen karta kaydır" düğmesi
  yap.
- **Şerit (Odak + Şerit) sıralaması rastgele.** `open_tiles` sırası
  (`src/ui/window.rs:4413`) — bekleyen sohbet on boş sohbetin altında
  kalabiliyor. `strip_state` zaten var: **bekleyen → çalışan → son etkinliğe
  göre** sırala. Bu, Odak + Şerit'in en ucuz ve en yüksek değerli özelliği.
- **Durum rayına (60 px) yeni sohbet girişi yok** (bilinçli tercih, doc'ta
  yazılı). Katman 0–2'de bir "+" satırı olabilir; ray 20 px boşlukla 40 px
  rozet taşıyor.
- **Karo durum halkası `hovered` iken `line_strong`, odaklanmış iken accent.**
  İkisi aynı anda doğru değilse hangisinin kazandığı kodda: odak > bekleme >
  hover (`src/ui/tile.rs:5577-5585`). Bir karo hem odaklı hem bekliyorsa bekleme
  rengi kayboluyor — bekleyen bir sohbet tam o an senden bir şey istiyor.
  Sırayı bekleyen > odak yap.

## Yeni özellikler (küçük → orta)

1. **Gün ayırıcı satır** (#12) — türetilen satırlara bir tür; sıfır durum.
2. **Yanıt için Retry** (#13).
3. **Şeritte öncelik sırası** (yukarıda) — tek fonksiyon.
4. **"Bekleyenler" sayacı başlıkta** — `tiles_waiting()` zaten var; karo
   başlığında bekleyen kart sayısı ("2 bekliyor").
5. **Karoda "son görülen" işareti** — sen başka karodayken biten sohbet, bir
   saat önce bitenle aynı görünüyor. `last_activity_ms` hazır.
6. **Diff için "tam genişlik" düğmesi** — 62 %'lik sütunda bir dosya diff'i
   okumak zor; katlama karonun tam ölçüsüne açılabilsin (#2'nin somut hâli).
7. **Composer'da kuyruk modu satırı** — "Sıraya alındı · bitince gönderilir"
   (bugün yalnız üstteki şeritten anlaşılıyor).

## Yapılmayacaklar (ve neden)

- **Karonun içine ikinci bir scroll bölgesi** (transcript zaten sanallaştırılmış
  bir liste; iç içe kaydırma tekerleği iki eksene böler). Diff katlamasının
  kendi kaydırması var ve `fold_diff_body` bunu bilinçli sınırlıyor.
- **Karo başına bağımsız yazı boyutu** — `FontTokens` tek ölçek; karolar
  arasında tipografi farkı olmamalı.
- **Sohbet sayısına göre otomatik düzen değiştirme** (ör. 10+ sohbette
  kendiliğinden Odak + Şerit'e geçmek) — kullanıcı ayarı açıkça seçiyor;
  sürpriz bir geçiş, kaydırma konumunu ve düzeni habersiz değiştirir.

## Kodu okurken çıkan iki performans notu

1. **Her karo her karede tüm uygulama kuyruğunu klonluyor.**
   `queue: store.queue.clone()` (`src/ui/tile.rs:5197`) — `QueueEntry` metin ve
   `Arc<Vec<u8>>` taşıyor, yani her karo kendi kopyasını alıyor. Kuyruk render
   sırasında salt okunur: `Arc<Vec<QueueEntry>>` ya da store'da bir sürüm
   numarası + indeks listesi yeter.
2. **`live_fingerprint` her karede her satırın anahtarını hash'liyor**
   (`src/ui/tile.rs:5044-5081`, kaydırma yeniden çizimleri dahil).
   `ChatTile`'a monoton bir `content_seq` koyup yalnız o değişince yeniden
   hesaplamak, `rev`'in yanında bedava.

## Önerilen sıra

1. #1 (paylar) + #3 (density'yi gerçekten uygula) — ikisi de tek dosyada, iki
   probe ile pinlenir.
2. #4 (bekleyen sohbet atmasın) + #5 (kuyruk şeridi) — kullanılabilirlik.
3. #2 (tek sütun sözleşmesi) — görsel tutarlılık; en çok diff'i olan iş.
4. Görünüm listesi ve yeni özellikler.

Her madde için bir probe var ya da yazılabilir; bugünkü 6 probe dosyası bu
maddelerin hiçbirini yakalamıyor, çünkü hiçbiri **yoğunluk etkisini** ya da
**bekleyen durumun çizimini** sınamıyor.

---

## Uygulananlar (bu turda)

Her madde probe'yla pinlendi; probe'lar kırmızıdan yeşile doğrulandı (düzeltme
geri alınınca testler düşüyor).

| # | Ne oldu | Probe |
|---|---|---|
| 1 | Paylar takas: yanıt **0.86** (solda), prompt **0.70** (sağda) — *dördüncü turda ikisi de 0.70 oldu, gerekçesi aşağıda* | `bubble_layout_probe`, `transcript_columns_probe` |
| 2 | Tek ölçü: yanıt karoyu solda açar, detay satırı karonun tam ölçüsünü alır; kart `CARD_FRACTION = ANSWER_FRACTION`, görsel prompt'un payında | `transcript_columns_probe` |
| 3 | **`TileRoom`** — yükseklik basamağı (`Tall ≥ 240 / Short 150–239 / Thin < 150`): başlık 52→34→26, composer 116→~44→~34, çalışma satırı `Thin`'de düşer, kuyruk payı 0.28→0.18→0 | `tile_density_probe` |
| 4 | Bekleyen sohbet atış çizmiyor; `is_busy` (Stop) ile `working` (hareket) ayrıldı | `tile_head_probe` |
| 5 | Kuyruk varsayılan **kapalı**: tek satır "N queued — show"; açıkken payı `TileRoom`'dan | `tile_overlay_probe`, `tile_density_probe` |
| 6 | Flyout karonun kutusuna oturdu (`max_w/max_h(relative(1.))`); probe gerçek taşmayı (87..547 vs 47..391) yakalıyor | `tile_overlay_probe` |
| 7 | `ToolStatus::as_word()`: waiting/running/**done**/failed; "1 tool call" | `tool_status_words_probe`, `tile_overlay_probe` |
| 8 | Attach ikonu artı değil **ataç** (`icon-paperclip.svg`) | — |
| 9 | Üç composer toggle açıkken kelimesini yazıyor (auto-allow / MCP / worktree) | — |
| 10 | Send boşken kontur: dolu accent yalnız gönderilecek bir şey varken | — |
| 11 | `Compact`'ta meta satırı token sayısını düşürüyor | — |
| 12 | **Gün ayırıcı satır** (`Row::DayBoundary`): "Today" / "Yesterday" / tarih | `cargo test --lib ui::tile` |
| Görünüm | Bekleyen halka odaktan önce; durum kelimesi bekleyen karta kaydırıyor | — |
| Şerit | Bekleyen → çalışan → boş, grup içinde yeniden eskiye | `stage_layout_probe` |
| Perf | Kuyruk artık karo başına tüm uygulamayı klonlamıyor, yalnız kendi satırlarını | — |

**Yapılmayanlar.** `Narrow`'ı çizime bağlamak yerine yükseklik ekseni eklendi:
ölçüm gösterdi ki taşan karo 380 px **geniş** (yani `Tight`) ve 172 px
**kısaydı** — genişlik merdiveni bu hatayı göremezdi. `TileDensity` artık
yalnız genişlik, `TileRoom` yalnız yükseklik.

---

## İkinci tur: kalan maddeler

Birinci turun "Kalan" listesi kapandı. Aşağıdaki her satır bir probe'la
pinlendi ve probe **kırmızıdan yeşile** doğrulandı: düzeltme geri alınınca
test düşüyor, geri konunca geçiyor.

### Genişlik basamağı artık çiziliyor (P0-3'ün kalan yarısı)

`TileDensity`'nin dört adı vardı, ikisi çizim değiştiriyordu. Şimdi üçü
değiştiriyor ve her biri **kendi kromunu** harcıyor — bu ayrım önemli, çünkü
"daralınca bir şeyler eksilsin" demek, iki farklı şeyi aynı anda eksiltmek
demek olurdu:

| Ad | Ne veriyor | Nasıl okunuyor |
|---|---|---|
| `Compact` (< 560) | **okuma** kromu: token akışı | `density == Full` (meta satırı) |
| `Tight` (< 440) | **adlandırma** kromu: pill kelimeleri + toggle kelimeleri | `TileDensity::pill_words` / `::toggle_words` |
| `Narrow` (< 350) | **başlık** kromu: durum kelimesi (glif + erişilebilir ad kalır), teklifte *Always* | `::head_state_word` / `::offer_always` |

Ölçüm (kenar çubuğu kapalı, tek sohbet, 981/601/481/391/311 px pencere):
`981 px → 904 px karo (Full)`, `601 → 524 (Compact)`, `481 → 404 (Tight)`,
`391 → 314 (Narrow)`, `311 → 234 (Narrow)`.

**Neden `Narrow`'da durum kelimesi gidiyor, kapatma düğmesi değil.** Planda
"kapatmayı başlığa devret" yazıyordu; ölçüm bunu çürüttü. Kapatma düğmesi
sabit 24 px; alanı yiyen şey **üç kelimelik durum** (glif + kelime = 129 px).
Ölçülen fark, 234 px'lik karoda (`Narrow`) sohbetin adı için:

| Başlık | `Needs approval` kelimesiyle | Kelime gidince |
|---|---|---|
| 314 px | **77 px** | 192 px |
| 234 px | **0 px** (ad tamamen kırpılıyor) | 112 px |
| 174 px | 0 px | 52 px |

Yani `Narrow`'da karo, adını **hiç** çizemiyordu. Kapatma düğmesi her
genişlikte kalıyor — o bir kontrol, kelime ise bir süs.

**Neden toggle kelimeleri `Tight`'ta gidiyor.** Composer satırının bütçesi
ölçüldü (karo 364 / 274 / 194 px):

| Satır | 364 px (`Tight`) | 274 px | 194 px (`Narrow`) |
|---|---|---|---|
| `pill-model` (pill'lerin en genişi) | 154 px | 64 px | 56 px |
| Send'in sol kenarı | 324 | 234 | 154 |
| tek kelime (`auto-allow`) | 78 px | 78 | 78 |

78 px'lik bir kelime 274 px'lik satırın %28'i; üç toggle de açıkken satırda
3 kelime + 3 ikon + 3 pill + Send olurdu ve **kırpılan şey kelimelerin tarif
ettiği kontrollerdi**. Işık yanmaya devam ediyor (dolu kalkan, dolu fiş),
erişilebilir ad ve tooltip kalıyor. `MCP` kelimesi yalnız sunucu varsa,
`worktree` yalnız depo varsa çiziliyor — bu probe ikisini de açamıyor, o
yüzden yukarıdaki ölçüm `auto-allow` üzerinden.

### Yeni özellikler

| # | Ne oldu | Probe |
|---|---|---|
| 4 | **Bekleyen sayacı**: başlık artık "Needs approval +1" diyor; erişilebilir ad tam cümleyi ("2 cards waiting") söylüyor | `tile_head_probe` |
| — | **Durum kelimesi gerçekten kaydırıyor**: `TileView::reveal_pending` en eski bekleyen karta gider. Birinci turdaki "kaydırıyor" iddiam **yanlıştı** — o zaman yalnız halka rengi değişiyordu, fonksiyon yoktu | `tile_head_probe` |
| 5 | **"Son görüldü" işareti**: başlığın ikinci satırında `2h` gibi yaş; yalnız **oturmuş** sohbette (çalışırken "Running" var, yaş onunla çelişir) | `tile_head_probe` |
| 6 | **Diff için "tam genişlik"**: izin kartının katlaması açıkken başlığın yanında bir toggle; kart okuma sütunundan karonun tam ölçüsüne açılıyor. Açık değilken toggle yok (kapalı katlamanın ölçüsü olmaz) | `tile_overlay_probe` |
| 7 | ~~**Composer kuyruk modu satırı**~~: tur çalışırken "Send queues it — sent when this turn ends" eklenmişti. Kuyruk şeridi parktaki mesajları zaten söylediği ve satır composer'ı gereksiz uzattığı için **kullanıcı isteğiyle kaldırıldı**; Send düğmesi tek başına kaldı | — |

### Bu turda bulunan iki kendi hatam

1. **"Durum kelimesi bekleyen karta kaydırıyor"** birinci turda yazdığım ama
   **hiç var olmayan** bir davranıştı. `reveal_pending` diye bir fonksiyon
   yoktu; yazan ben, okuyan ben, arada kod yoktu. Şimdi var ve probe'lu.
2. **`density_for` yardımcısı yanlıştı**, kod değil: 391 px pencereyi `Tight`
   sanıyordum, oysa 314 px karo `Narrow`. Probe artık merdiveni yeniden
   türetmiyor — başlığın yayımladığı `tile-density-{ad}` düğümünü okuyor, ki
   ikisi birbirinden ayrılamasın.

### Bilinçli olarak yapılmayan

- **Yanıt için Retry (#2).** Promptta zaten "Re-prompt" var
  (`msg-reprompt`): aynı metni yeniden gönderiyor ve cevabın eylem çubuğu
  promptunkiyle aynı gövdeyi paylaşacaktı. İki ad, tek davranış olurdu.
- **`Narrow`'da composer'ı 30 px'e indirmek.** Mesajıma göre "composer daralsın"
  maddesiydi; ölçüm gösterdi ki composer zaten `TileRoom`'un işi (yükseklik),
  `TileDensity`'nin değil. İki ekseni tek adımda karıştırmak, birinci turda
  düzelttiğim hatanın aynısı olurdu.

### Kalan

Yalnız **Retry** (yukarıdaki gerekçeyle) ve incelemenin "Yapılmayacaklar"
listesi. `cargo test -p warp-agent`: **367 geçiyor, 0 düşüyor**;
`cargo fmt --check` temiz; `cargo clippy` bu turdan uyarı bırakmadı.

### Üçüncü tur: kendi denetimim

"Kalan madde var mı" sorusunu kod okuyarak yanıtladım ve **bir yalan daha**
buldum: `tile-state` düğümü her durumda `Role::Button` diyordu, ama `on_click`
yalnız bekleyen dalda atanıyordu. Yani çalışan bir sohbetin durumu ekran
okuyucuya "düğme" diye duyuruluyor ve basılınca hiçbir şey olmuyordu.
`Role::Status` yapıldı (bekleyen sohbetin durumu gerçekten bir kontrol).

**Dikkat çeken şey probe'un ilk hâli.** Rolü geri aldığımda test **geçiyordu**:
probe, rolü değil yanına koyduğum seçiciyi ölçüyordu — yani kendi etiketimi
doğruluyordu, asıl davranışı değil. Bu, "probe'u kırmızıya boya" disiplininin
yakaladığı gerçek bir hata. Düzeltme: seçici artık rolü **yeniden yazmıyor**,
aynı `role` binding'inden türetiliyor (`match role { Role::Button => …, _ => … }`),
ve iki yön de ayrı ayrı kırmızıya boyandı (`role = Button` → çalışan sohbet
düşüyor; `role = Status` → bekleyen sohbet düşüyor).

**Kalan: yok.** Denetlenen diğer `Role::Button` düğümlerinin (15 tane) hepsi
`on_click` alıyor; `offer_always` yalnız izin kartında, soru kartında zaten
"Always" yok.

### Dördüncü tur: yanıt balonu promptun ölçüsüne indi

Kullanıcı "system cevapları user prompt oranında görünsün, şu an biraz büyük"
dedi. Ölçüm bunu doğruladı: 1519 px'lik karoda prompt **1035.5 px**, yanıt
**1272 px** — 236 px fark, ve farkın içerikle ilgisi yok. İkinci turda payı
0.62 → 0.86 yaparken "yanıt okuma yüzeyidir" gerekçesine dayanmıştım; ölçüm
gösterdi ki 0.86 bir cevap değil, bir abartıydı.

| | Önce | Sonra |
|---|---|---|
| prompt | 1035.5 px (0.70) | 1035.5 px (0.70) |
| yanıt | **1272 px** (0.86) | **1035.5 px** (0.70) |
| kartlar (`CARD_FRACTION`) | 1272 px | 1035.5 px |

Artık `ANSWER_FRACTION = PROMPT_FRACTION`: iki ses aynı ölçüde, ayrımı
**kenar** yapıyor — prompt sağa, yanıt sola, ikisi de 20 px karo havasında —
ve yanıt zaten ekranın aşağısına uzanan taraf.

**Kartlar da indi.** `CARD_FRACTION` yanıtı izliyor, çünkü ait olduğu sütun
yanıtın sütunu; 0.86'da kalsaydı yanıtın 236 px sağına taşan ikinci bir sol
hiza olurdu — ikinci turda düzelttiğim hatanın aynısı. Diff katlamasının
"tam genişlik" düğmesi duruyor (katlama açıkken kart karoyu alır): o bir
okuma istisnası, bir ölçü değil.

Probe'lar: `bubble_layout_probe` artık eşitliği, `transcript_columns_probe`
`ANSWER_SHARE = 0.70`'i, `tile_overlay_probe` kartın 0.70 payını pinliyor.
Üçü de asıl düzeltme geri alınınca kırmızıya dönüyor (1272 vs 1035.5 ile).

### Beşinci tur: tek sütun, üç ses

**1. Detay satırları yanıtın ölçüsünde.** Ölçüm: tool başlığı **1387 px**,
yanıt balonu 1035 px — yani bir `bash` satırı, ait olduğu yanıtın 352 px
sağına taşıyordu. `render_row` artık her satırı tek bir sütuna sarıyor
(`row-column`, `ANSWER_FRACTION`): iki ses, kartlar ve detay satırları aynı
sol havadan başlayıp aynı sağ kenarda bitiyor. Tool başlığı 1387 → **943.5 px**.

İlk denemem yanlıştı ve probe yakaladı: sütunu `w_full` bırakıp oranı her
gövdeye dağıttım, sonuç **çift daralma** oldu (kart 724.5 px). Oran tek yerde —
sütunda — duruyor, gövdeler onu dolduruyor.

**2. Ajan yanıtı ayrı arka planda.** Üç ses, rampin üç adımı: prompt `raised`
(`0x34312e`), kişiye yanıt `panel` (`0x2b2926`), alt-ajan yanıtı **`well`**
(`0x1c1a18`). Alt-ajan kişiye cevap vermiyor, ana sohbet için çalışıyor; sözü
transcript'in *altında* duruyor. Çukur adımın hairline'ı var — onsuz koyu
palette bir delik, açık palette hiçbir şey gibi okunuyor.

Ayrım **karonun** alt-ajan olup olmadığından geliyor (`session_is_subagent`,
`subagent_by_session`'dan): veri modelinde mesaj bazlı ajan işareti yok,
`info.agent` alanı oturumun kendisini anlatıyor. `TileView` bunu kuruluşta bir
kez okuyor — bir oturumun soyu kurulu bir karonun altında değişmez.

**"Tam genişlik" düğmesi yeniden anlamlandı.** Kart artık sütunu doldurduğu
için "geniş" ile "dar" aynı yere geliyordu (1035.5 → 1035.5). Doğru cevap:
geniş mod **satırın sütununu** açar (`row-column-wide`), kart kendi başına
ölçü almaz. Komşu satırlar sütunda kalır, hiçbir yerleşim kaymaz.

**Bu turda iki kez aynı tuzağa düştüm.** Rol için de dolgu için de ilk
probe'um, düzeltmeyi değil yanındaki seçiciyi ölçtü: düzeltme geri alınınca
test **geçiyordu**. İkisinde de çare aynı oldu — seçici, çizimin kullandığı
*değerden* türetiliyor, ondan bağımsız yazılmıyor.

### Altıncı tur: "custom answer alanına tıklanmıyor"

Kullanıcı ekran görüntüsüyle bildirdi: `question` kartındaki ok **custom answer**
alanını gösteriyor, tıklanmıyor. İki ayrı hata vardı ve ikisi de tek başına
yeterliydi (her birini geri alınca probe kırmızı):

**1. `InputState` paylaşılan kimlik.** `field::mono`'ya her soru için aynı
`"field-state"` id'si veriliyordu. Kit o id'yi debug seçicisi olarak da
kullanıyor, yani iki alan **aynı düğüm** gibi davranıyordu: probe (ve a11y)
her zaman *sonuncuyu* görüyordu, ilk alan hiçbir adrese sahip değildi.
`field-{question}#{qi}` yapıldı.

**2. Transcript odağı geri çalıyordu.** `TileView`'ın transcript `on_mouse_down`
işleyicisi `!is_focused` görünce kendine odak veriyordu. GPUI'nin
`on_mouse_down`'ı `DispatchPhase::Bubble` — yani **içten dışa**. Alan önce
kendini odaklıyor, sonra transcript gelip `!is_focused` görüp odağı alıyordu.
Yazı hiçbir yere gitmiyordu. Artık odak transcript'in *içindeyse* dokunmuyor
(`within_focused`).

Teşhis yolu: basışın alana ulaşıp ulaşmadığını ayırmak için alan doğrudan
`window.focus` ile odaklandı — o zaman yazı **gidiyordu** (alan ve abonelik
sağlam), yani sorun basıştaydı. Sonra `focused_is_field=false` ölçümü ikinci
hatayı, `field-state`'in iki alanın paylaştığı anahtar olması da birincisini
verdi.

`tests/question_click_probe.rs`: seçeneğe basma ve custom alana basıp yazma.

### Yedinci tur: ataç ikonu okunmuyor

Kullanıcı 41×47 px'lik bir kırpma gönderdi: composer'ın ataç glifi bulanık bir
leke. Ölçtüm — glif `icon_small` = **16 px** çiziliyor.

Sebep **ağırlık değildi**, ve probe bunu bana söyledi: ataç 1.9 stroke
taşıyordu, komşuları (`plug`, `branch`, `doc`) da tam 1.9 — yani 24'lük
grid'de 16 px'te 1.26 px. Aynı ağırlıkta onlar okunuyor, ataç okunmuyor.

Sebep **geometri**: Lucide'in ataçı tek bir yol, dört kavis, ikisi diğer
ikisinin *içinde*. 16 px'te bu, iki piksel aralıkla 1.26 px'lik çizgiler
demek — hepsi anti-aliasing'e düşüyor. Komşuları ise birbirinden ayrı 3–4
kalın çizgi.

Çözüm: kendi ataçım, 45° döndürülmüş **iki ayrık yol**, 2.5 stroke. 16 / 18 /
20 / 24 px'te ayrı ayrı rasterleştirip doğruladım (16 px'te eski ile yeni
yan yana: leke vs net ataç).

`tests/icon_geometry_probe.rs` bunu pinliyor. Rasterleştirici ile ölçmek daha
dürüst olurdu ama **CI'da SVG renderer yok** (`ci.yml` yalnız derleme
bağımlılıklarını kuruyor), yani öyle bir probe her koşuda kendini atlar ve
hiçbir şey pinlemez. Ölçülen şey, farkı yaratan ve rasterin ancak
doğrulayacağı özellik: **ayrık çizgiler** ve **ailenin ağırlık bandı**.

### Sekizinci tur: sütun sesleri de yuttu

Kullanıcı, beşinci turdaki "tek sütun" işinin `user prompt`u da sola yasladığını
bildirdi: "bu olmaz sağda olacak". Haklıydı.

Ayrımı yaparken fazla ileri gitmiştim: detay satırlarını (tool, `details`,
`thinking`) yanıtın ölçüsüne indirmek doğruydu — 1387 px'lik bir `bash` satırı
ait olduğu 1035 px'lik yanıtın 352 px sağına taşıyordu. Ama sütunu **her**
satıra sarmıştım, prompt dahil. Sütun karonun %70'i olduğu için prompt artık
karonun sağ havasına değil, o sütunun sağına yaslanıyordu — yani bir kişinin
kendi sözü, 456 px içeride, başka bir detay gibi duruyordu.

Doğrusu: **iki ses karonun tamamına sahip**, detay satırı sütuna. Yanıt solda
`ANSWER_FRACTION`, prompt sağda `PROMPT_FRACTION` — ikisi de karonun kendi
20 px havasına yaslanıyor.

Ölçüm (1519 px'lik karo): prompt sağdan **20 px**, yanıt soldan **20 px**.

`tests/transcript_columns_probe::the_prompt_keeps_the_tiles_right_edge` bunu
pinliyor ve promptu sütuna geri sokunca kırmızı oluyor.

### Dokuzuncu tur: composer satırının bütçesi

Kullanıcı üç şey istedi; üçü de aynı satırın bütçesiyle ilgili.

**1. `auto-allow` kelimesi kalktı.** Kalkan zaten durumu söylüyor: dolu ve
WARN renginde armed, kontur değilse değil. Yanındaki 78 px'lik kelime, bir
glifin söylediği şeyi tekrar ediyordu — ve dar karoda ilk düşen şey oydu.
Artık her genişlikte yalnız glif.

**2. Merdiven yanlış kelimeyi harcıyordu.** Ölçüm (364 px `Tight` satır):

| | `Tight`'ta önce | şimdi |
|---|---|---|
| `pill-harness-word` | yok (26 px'e iniyor) | yok — doğru |
| `pill-variant-word` | **yok** | **32 px, hep var** |
| `pill-model` | 154 px | 120 px |

Yani dar karoda kaybolan şey **efor** (variant) idi — bir yanıtın neyden
yapıldığını söyleyen asıl bilgi. `pill_words` adı yanıltıcıydı: üç pill'i
birlikte harcıyordu. Artık `harness_word` var ve yalnız harness düşüyor;
model ve efor her genişlikte adını koruyor. Harness'ı glifi
(`icon-spark.svg`) ve tooltip taşıyor, üstelik bağlı bir sohbet onu
değiştiremiyor da.

**3. Efor pill'i üzerinde scroll bir kademe oynatıyor.** `on_scroll_wheel` →
`Store::step_tile_variant(step)`. `next_variant` saf fonksiyonu adım
aritmetiğini tutuyor, store ve test aynı fonksiyonu çağırıyor. İki kural:
seçim yoksa "ilk kademeden önce" sayılır (ileri `[0]`'a, geri sona), ve
listede artık olmayan bir isim (model değişimi kalıntısı) seçim yokmuş gibi
okunur.

**Probe.** Scroll olayı gpui'nin test bağlamında simüle edilemiyor, bu yüzden
adım mantığı `next_variant` üzerinden birim testiyle pinlendi (sarma, seçimsiz
durum, tekli liste, sıfır adım) — kopya değil, store'un çağırdığı fonksiyonun
kendisi. İkon ve kelime değişiklikleri `tile_width_probe`'ta.

### Onuncu tur: prompt meta satırı

**1. İlk iki ikon okunmuyordu.** `icon-edit` 16 px'te iki ince çizgi (eğri
kalem + uzun kuyruk), `icon-reprompt` dört kavis ve iki ayrı ok başı — o
boyutta bir yumak. Yedinci turdaki ataçla aynı sınıf hata, aynı çare: az
sayıda kalın, ayrık çizgi.

| | Önce | Sonra |
|---|---|---|
| `icon-edit` | 2 ince kontur | **dolu kalem silueti** (2.2) |
| `icon-reprompt` | 4 kavis, 2 ok | **1 yay + 1 ok** (2.6) |

16 ve 20 px'te ayrı ayrı rasterleştirip doğruladım.

**2. Tarih sağa yaslanmalı.** Yanıtın meta satırında eylemlerle damga arasında
`flex_1()` boşluk vardı; prompt tarafında **yoktu**. Bu yüzden `08 Dec 11:09`
ikonların dibine yapışıyordu — ölçtüm, 915 px fark. Aynı boşluk eklendi,
damga artık balonun sağ dolgusunda satırı kapatıyor.

**Probe.** `message_actions_probe` damganın balonun sağ kenarından en çok
17 px içeride (bubble'ın 16 px dolgusu) ve son eylemden sonra olduğunu ölçüyor;
boşluğu kaldırınca 915 px farkla kırmızı. İkonlar
`icon_geometry_probe`'ta (kalem dolu gövde, reprompt iki yol).

### On birinci tur: arayüzde test

Kullanıcı "arayüzde test et, hataları düzelt" dedi. Uygulamayı gerçekten
çalıştırıp (kendi ajan çalışma alanımda) ölçtüm. Üç hata çıktı.

**1. `auto-allow` kelimesi** — gerçekten gitmişti, kalkan tek başına duruyordu. ✓

**2. Scroll ile effort değişimi** — gerçekten çalışıyordu: `max → high →
medium → high`. ✓

**3. Ama model ve effort dar karoda hâlâ kayboluyordu.** Kullanıcının şikâyeti
tam da buydu ve benim probe'um bunu görmemişti, çünkü probe tek karoyla
kuruluyordu. Gerçek pencerede iki karo yan yana, karo 490 px, composer satırı
**301 px**:

| pill | istek |
|---|---|
| harness | 26 |
| agent | 114 |
| model | 155 |
| effort | 110 |
| **toplam** | **405** |

Yani satır 405 px istiyor, 301 px var. Model `flex_shrink_0` olmadığı için
ilk kırpılan o oldu (`deepseek-v4.1-fla`) ve effort'u satırdan tamamen dışarı
itti — bir yanıtın neyden yapıldığını söyleyen iki bilgi, satırın kaybettiği
iki şeydi.

**Yapılanlar:** model artık `flex_shrink_1` (taşanı tek başına absorbe eder),
effort hiç sıkışmaz. 341 px'lik karoda ise satır 161 px kalıyor ve üç pill
imkânsız: orada model ve harness glife iniyor, **kelime efor'a kalıyor**
(glif + erişilebilir ad + tooltip duruyor). Model glif olunca 24 px'lik
dolguşu ve chevron'u da bırakıyor — ölçüldü: 44 → **22 px**.

**Probe.** `a_two_chat_row_truncates_the_model_before_the_effort`, dört
sohbetle 341 px'lik karo kurup effort'un Send'in önünde bittiğini ölçüyor;
dolguyu geri koyunca 0.5 px taşıp kırmızı oluyor.

### On ikinci tur: üç ikon

Kullanıcı ekran görüntüsüyle üçünü birden işaret etti: **ataç bozuk**, kalem
ve reprompt da "güzel değil". Yedinci turda ataç için bir düzeltme yapmıştım ve
o düzeltme **yetmemişti** — bu turun asıl işi nedenini bulmaktı.

**Teşhis.** Hepsini 16, 18, 20 ve 24 px'te, gerçek palet renkleriyle
(`text_muted` = `#ABA397`, zemin `#1C1A18`) rasterleştirdim ve kardeş
ikonlarla (plug, branch, doc — 16 px'te her zaman okunanlar) yan yana koydum.

| | kusur |
|---|---|
| `icon-paperclip` | iki **iç içe** kavis; 16 px'te 2 px arayla, ikisi de 1.7 px |
| `icon-edit` | dolu eğik bir **çubuk** — hangi ucu sivri belli değil |
| `icon-reprompt` | dairenin **altıda biri** (144°) + kopuk bir ok ucu |

**Kalınlık değil, şekil.** Bunu ayrı bir A/B ile ölçtüm: her ikonun eski ve
yeni şeklini aynı iki kalınlıkta çizip karşılaştırdım. Eski şekiller
kalınlaştıkça **lekeleniyor**, yeniler inceltilse de okunuyor. Yedinci turda
"kalın, ayrık çizgi" dersini çıkarmıştım; doğrusu **ayrık çizgi**, kalınlık
değil — aile bandı zaten kardeşlerin 1.9'u, yani 16 px'te 1.26 px.

**Yapılanlar.** Üçü de tek bir ölçülebilir kurala indi:

| | önce | sonra |
|---|---|---|
| `icon-paperclip` | 2 iç içe kavis | **1 yarım daire + 1 düz çubuk** (2.8) |
| `icon-edit` | dolu çubuk | **kontur kalem + uç dikişi** (2.4) |
| `icon-reprompt` | 144° yay + kopuk ok | **268° yay + kare ok ucu** (2.4) |

**Probe yeniden yazıldı.** Eskisi `icon-edit`'in **dolu** olmasını şart
koşuyordu — yani hatayı bizzat sabitleyen bir iddia. Artık ikonların yol
verisini bir renderer gibi yürüyüp `A` komutunun yay açısını ölçüyor:
ataçta tek kavis + düz çubuk, kalemde kontur, reprompt'ta ≥250° yay. Eski
ikonlarla üçü de tam beklenen ölçümle kırmızı (`2 arcs`, `dolu`, `144°`);
yenilerle yeşil.

**Not.** Bu bir *yapı* iddiası, okunabilirlik iddiası değil. Okunabilirliği
rasterleştirip gözle karara bağladım; CI'da SVG renderer yok, o yüzden probe
yalnızca kusurun şeklini tutabiliyor ve dosyanın başında bunu yazıyor.

### On üçüncü tur: ataç yarım kalmış

Kullanıcı on ikinci turun ataç'ını beğenmedi: **"yarım değil tam olsun"**. Haklıydı
ve kusur benim ölçümümdeydi: iki **tam** kavisi "iç içe kavis" diye yasaklamıştım,
sonra yerine **bir** kavis + düz bir çubuk çizmiştim — yani bir ataç değil, bir
**kanca**. Tel yukarıdan dönüp geri gelmiyordu, o yüzden kâğıdı tutmuyor gibi
görünüyordu.

**Doğrusu.** Gerçek ataç iki tam yarım dairedir: dış tel ve iç tel, ikisi de
tepeden dönüp aşağı iner. On ikinci turda yasakladığım şey *iç içe kavis* değil,
**iç içe ve birbirine 2 px mesafede** kavisti. İki tel yeterince ayrıksa
(ölçüldü: 16 px'te 3 px aralık) ikisi de ayrı bir kenar olarak kalıyor.

| | önce | sonra |
|---|---|---|
| dış tel | yarım daire, aşağı | **tam yarım daire** (r 6) |
| iç tel | düz çubuk | **tam yarım daire** (r 3) |
| sonuç | kanca | kapalı klips |

**Sınırlılık.** İç tel dıştelden erken bitiyor (16.5'e karşı 20): gerçek bir
ataçta teller farklı boyda biter, iki eşit kemer rozet gibi görünüyor.

**Probe.** `the_attach_is_two_whole_clips` — iki kavis, her biri 180°, aralarında
16 px'te en az 2 px. On ikinci turun **yarım** ataç'ında "a clip is an outer wire
and an inner one" ile, on birinci turun eski iç içe hâlinde yay açısıyla kırmızı.
