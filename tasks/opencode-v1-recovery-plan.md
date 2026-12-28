# OpenCode v1 "Running"da Takılı Kalma — Teşhis ve Düzeltme Planı

Durum: **uygulandı** (2026-12-24). Onaylanan kararlar: önce prompt içermeyen
tanı logları, önerilen süreler (Stop 20 sn, reattach sessizlik penceresi
60 sn), tam çözüm tek sette, ve fresh child'da yarım kalan turn için güvenli
`interrupted` + görünür sebep. Windows'ta gerçek OpenCode v1 ile manuel kabul
testi (T5.3) kullanıcı tarafından yapılacak; otomatik adapter/runtime testleri
ve Linux testleri yeşil.
İlgili belgeler: [`spec/SPEC-turn-recovery.md`](../spec/SPEC-turn-recovery.md),
[`tasks/plan.md`](plan.md), [`tasks/todo.md`](todo.md) (T10, T11, T14, T23).

## Kısa cevap

Recovery'yi tamamen kaldırmak doğru çözüm değil. Sorun iki katmanlı:

1. **OpenCode v1 adapter'i recovery için yeterli turn kanıtı üretemiyor.**
   `opencode-v1` gözlemi yalnızca canlı SSE `session_status` haritasına ve
   bellekteki ask listesine bakıyor; bu harita her attach/reconnect'te
   temizleniyor, sunucu v1'de durumu yeniden oynatmıyor (replay yok). Ayrıca
   `ask_state_known = false` ve `turn_completed = false` sabit olduğu için v1
   hiçbir zaman `Completed` sonucu üretemiyor. Host yeniden başladığında v1
   recovery yolu `Active` görürse run `running` kalıyor, `Indeterminate`
   görürse `interrupted` oluyor.
2. **Runtime'daki bir run yalnızca SSE terminal event'iyle kapanıyor.**
   `Reattach` edilen run'ın `TurnTracker`'ı boş ve hiçbir transcript/poll
   uzlaştırması yok. SSE `Idle`/`Error` event'i kaçarsa (reconnect sırasında
   event kaybı, OpenCode oturumunun sunucu tarafında takılması, orphaned
   assistant/tool mesajı) run sonsuza kadar `running` kalıyor. `cancel`
   yalnızca `cancel_requested` yazıp `/session/{id}/abort` çağırıyor ve
   sonra yine bir `Idle`/`Error` event'i bekliyor; bu event hiç gelmezse Stop
   de görsel olarak hiçbir şey yapmıyor.

Yani kullanıcının gördüğü "Running ama ne cevap ne Stop ne Steer" durumu,
recovery'nin kendi başına kaldırılması gerektiğini değil, **v1 için
recovery ve aktif run takibinin eksik olduğunu** gösteriyor. Hedef şu olmalı:
bir v1 run'ı **ya gerçek sonucuyla biter, ya da sınırlı sürede görünür bir
`interrupted`/`cancelled` durumuna geçer**; sessiz `running` kalıcı olamaz.

Geçici emniyet olarak v1 auto-reattach'i kapatmak (her zaman görünür
`interrupted` üretmek) mümkün; ancak bu tek başına SSE'den `Idle` kaçan normal
run'ları ve Stop'u düzeltmez. Öneri: önce kısa vadeli emniyet, ardından
transcript tabanlı uzlaştırma.

## Kodda doğrulanan bulgular

- **GUI kapatmak host'u durdurmaz.** `Store::shutdown` yalnızca local client
  ve Flow worker'ı durdurur
  ([`src/store/mod.rs`](../src/store/mod.rs), `shutdown`), pencere kapanınca
  `cx.quit()` çağrılır
  ([`src/lib.rs`](../src/lib.rs), `on_window_closed`). Door tarafında GUI
  bağlantısı kopunca yalnızca `detach_gui` çalışır; shutdown sinyali
  gönderilmez ([`crates/warp-agent-core/src/door.rs`](../crates/warp-agent-core/src/door.rs)).
  Bu nedenle kullanıcının gördüğü "kurtarma" ya host'un gerçekten yeniden
  başlaması (çökme, temiz stop, update, terminal/konsol kapanması vb.) ya da
  GUI'nin host'taki hâlâ nonterminal olan run'a yeniden bağlanmasıdır.
  **Önce bu ayrımın loglardan doğrulanması gerekir.**
- **v1 `observe_turn` yalnızca canlı SSE'ye güveniyor.**
  [`crates/warp-agent-core/src/harness/opencode.rs`](../crates/warp-agent-core/src/harness/opencode.rs)
  `observe_turn` (yaklaşık satır 625–663):
  - `session_status` map'inden `active` okunur; map her başarılı attach'te
    (`on_attached`) ve her stream kopuşunda `clear()` edilir (satır 287, 315).
  - `permissions` yalnızca bellek içi `pending` map'inden gelir (SSE'den
    dolmuştur; attach sonrası boş olması "ask yok" kanıtı değildir).
  - `questions` `/question` HTTP'sinden gelir; yine de classifier'a
    `ask_state_known: false`, `turn_completed: false` verilir.
  - Sonuç: `Completed` hiç mümkün değil; `active == Some(true)` değilse veya
    ask listeleri boş değilse gözlem `Indeterminate` olur
    ([`observation.rs`](../crates/warp-agent-core/src/harness/observation.rs)).
  - Aynı dosyanın testi bu sınırı açıkça doğruluyor:
    `v1_observation_stays_conservative_without_live_status_or_ask_proof`.
- **Recovery `Active` derse run `running` kalıyor ve sadece event bekliyor.**
  `decide_recovery` `TurnObservation::Active` için `Reattach` döner
  ([`reconcile.rs`](../crates/warp-agent-core/src/recovery/reconcile.rs)).
  `reattach_recovery_run`
  ([`runtime/service.rs`](../crates/warp-agent-core/src/runtime/service.rs),
  yaklaşık satır 4371–4420) kaydı `Running` yapar, `turn`/`idle_seen`
  durumunu sıfırdan başlatır ve hiçbir transcript tabanını doldurmaz.
  Runtime'da aktif run'lar için periyodik uzlaştırma, yeniden bağlanınca
  transcript okuma veya sessizlik zaman aşımı yoktur. `HarnessEvent::Connected`
  yalnızca pasif sağlık event'i sayılır; run'ları yeniden senkronlamaz.
  Ayrıca reattach sonrası gelen **ilk** event `Idle` ise `TurnTracker.activity`
  hâlâ `false` olduğu için `can_settle_on_idle()` `false` döner; event
  işlenir ama run settle olmaz ve `running` kalır
  ([`runtime/turns.rs`](../crates/warp-agent-core/src/runtime/turns.rs),
  [`runtime/service.rs`](../crates/warp-agent-core/src/runtime/service.rs)).
- **v1 SSE reconnect'te event tekrarı yok, boşlukta kaybolan event geri
  gelmiyor.** `oc::stream_events` EOF'ta döner
  ([`oc.rs`](../crates/warp-agent-core/src/oc.rs), `stream_events`); pump
  yeniden bağlanır, `session_status`'u temizler
  ([`opencode.rs`](../crates/warp-agent-core/src/harness/opencode.rs),
  `spawn_pump`). `session.idle` veya `message.part.updated` reconnect
  boşluğunda kaybolursa runtime run'ı terminal yapamaz.
- **Cancel, terminal event gelmezse kayboluyor.** `cancel_run`
  ([`runtime/service.rs`](../crates/warp-agent-core/src/runtime/service.rs),
  yaklaşık satır 3841–3928) `cancel_requested` yazar, `Adapter::interrupt`
  (`/session/{id}/abort`) için bir worker başlatır ve döner; run ancak sonraki
  `SessionStatus::Idle` veya session `Error` event'iyle `Cancelled` olur.
  `interrupt_session_with_error` (yaklaşık satır 6511–6531) abort hatasını
  kaydeder ama run'ı sonuçlandırmaz. `Idle` event'i hiç gelmiyorsa (oturum
  zaten idle, SSE kopuk, OpenCode tarafında takılı) run sonsuza kadar
  `running` + `cancel_requested` kalır. Bu yüzden Stop yanıtsız görünür.
- **OpenCode v1 tarafında bilinen üst kaynaklı takılmalar var.** Bunlar
  bizim katmanımızın neden terminal event alamadığını açıklıyor:
  - Sunucu yeniden başlarken yarım kalan assistant mesajları ve `running`
    tool part'ları için startup recovery olmaması:
    [anomalyco/opencode#19023](https://github.com/anomalyco/opencode/issues/19023).
  - Turn ortada ölünce session'ın sonsuza kadar busy kalması, `time.idle`
    gelmemesi, sonraki prompt'ların kuyruğa alınıp hiç işlenmemesi:
    [anomalyco/opencode#59559](https://github.com/anomalyco/opencode/issues/59559).
  - `GET /session/status`'un server modunda 404 dönmesi:
    [anomalyco/opencode#31337](https://github.com/anomalyco/opencode/issues/31337).
  Bu dış içerik yalnızca bağlam; bizim planımız bizim adapter/runtime
  tarafımızı garantili hale getirmeli.

## Doğrulanacak hipotezler (Faz 0)

- **H1 — Host yeniden başladı, v1 recovery yanlışlıkla `Active` seçti.**
  Surviving/adopted OpenCode child veya geç gelen `session.status busy`
  nedeniyle `Active` → `Reattach`; akabinde `Idle` gelmediği için run
  sonsuza kadar `running`. Loglarda host başlangıcı + recovery/recovery
  reattach görülür.
- **H2 — Host ayakta kaldı, SSE terminal event'i kaçtı.**
  Run zaten canlı host'ta `running`; SSE reconnect'i `Idle`/final event'i
  yutmuş veya OpenCode turn'ü sessizce ölmüş; runtime bunu fark edemiyor.
  Loglarda host restart yoktur, stream drop/reconnect vardır.
- **H3 — OpenCode v1 oturumu sunucu tarafında takılmış.**
  Transcript'te `time.completed` olmayan assistant mesajı / `running` tool
  part'ı var; `/session/{id}/abort` bile durumu temizlemiyor. Yeni session
  aynı sunucuda çalışır.
- **H4 — Yalnızca GUI gösterimi bayat.** Runtime'da run terminal olduğu halde
  GUI `running` gösteriyor. `runs show` terminal derse GUI reconciliation
  düzeltmesi gerekir. (Stop'a tepki vermemesi ve yeni oturumun çalışması
  nedeniyle daha düşük olasılık.)

## Plan

### Faz 0 — Kanıt toplama, tanılama ve kırmızı testler

**T0.1 — Takılı kalma anından kanıt paketi toplama (Windows).**
Kullanıcıdan/ortamdan: `warp-agent-cli status --json`, `runs --json`,
`runs show <RUN> --json`, `chat list --json`, `chat show <SESSION> --json`,
`harness health opencode --json`, `doctor --json`; `~/.warp/logs/` ilgili
günlük loglar; `~/.warp/agent/runtime.json` ve ilgili
`~/.warp/agent/runs/<run>.json`; işlem listesi (`warp-agent`,
`warp-agent-cli`, `opencode` PID/komut satırı). GUI kapatılmadan önce ve
sonra host PID'i karşılaştırılır.
**Kabul:** H1–H4'ten hangisinin gerçekleştiği kanıtla sınıflanır; host'un
yeniden başlayıp başlamadığı kesinleşir.

**T0.2 — Prompt içermeyen yapısal tanı logları.**
Recovery kararı (`Completed/Active/Reattach/Interrupted`), reattach,
cancel niyeti, abort sonucu, poll uzlaştırma sonucu, stream kopma/attach ve
watchdog tetiği bilgi seviyesinde loglanır; prompt/transcript asla yazılmaz.
**Kabul:** Takılı bir run için loglardan zaman çizelgesi çıkarılabilir;
mevcut gizlilik kuralları korunur.

**T0.3 — Fake v1 HTTP/SSE ile kırmızı testler.**
`FakeV1Http` benzeri test sunucusuyla üç senaryo yazılır: (a) transcript
tamamlanmış, (b) `Busy` sonrası hiç `Idle` gelmiyor, (c) SSE `Idle`
öncesinde kopuyor ve reconnect'te tekrar gönderilmiyor. Mevcut kodda run'ın
`running` kaldığı / `interrupted`a düşmediği gösterilir.
**Kabul:** Testler mevcut kodda kırmızı; düzeltme sonrası yeşil olacak.

### Faz 1 — OpenCode v1 için yetkili turn gözlemi

**T1.1 — `observe_turn`'ü transcript tabanlı kanıtla güçlendirme.**
`/session/{id}/message` yanıtındaki `time.completed`, assistant mesajı,
`pending/running` tool part'ları, assistant error'ları ve
`/question` + mümkünse permission listesi kullanılır. Pending ask yokluğu
kanıtlanamıyorsa bu açıkça `Indeterminate` kalır. Instance'ın **adopted
(surviving child)** mi yoksa **fresh child** mi olduğu gözleme yansıtılır.
**Kabul:** Aşağıdaki tablo birim testlerle sabitlenir:

| Transcript durumu | Instance | Gözlem |
|---|---|---|
| Prompt sonrası tamamlanmış assistant metni (`completed_ms`), unfinished tool yok, ask yok | fresh veya adopted | `Completed(text)` |
| Pending permission/question bulunabildi | herhangi | `Waiting` |
| Fresh çocukta yarım assistant / `running` tool | fresh | `Indeterminate` → `Interrupted` (görünür sebep: sunucu yeniden başladı, turn yarıda kaldı) |
| Son canlı event'lerle ilerleyen turn | adopted | `Active` (sadece sınırlı doğrulama penceresiyle) |
| Prompt transcript'te var, güvenli idle kanıtı yok | herhangi | `Indeterminate` → `Interrupted` (asla sessiz `running` değil) |
| Ask durumu kanıtlanamıyor | herhangi | `Indeterminate` → `Interrupted` |

**T1.2 — Fresh child recovery'de `Active` tahminini kaldırma.**
Host yeniden başlayıp yeni OpenCode child başlattıysa eski turn'ü `Active`
diye reattach etmek yerine transcript tamamsa `Completed`, değilse
`Interrupted` üretilir. Böylece "kurtarma" yanlış pozitifle sonsuz Running
üretmez.
**Kabul:** Host yeniden başlatma + tamamlanmış transcript testi `Completed`
ve doğru metinle döner; yarım transcript `Interrupted` + sebep döner; hiçbiri
`running` kalmaz.

**T1.3 — Adopted child için sınırlı canlı doğrulama.**
Adopted child'da gözlem hemen `Active` demez; kısa bir gözlem penceresinde
(karar T4.1'de netleşecek, örn. 15–30 sn) canlı `session.status` veya
transcript/part ilerlemesi görürse `Active` döner. Pencere içinde hiçbir
ilerleme yoksa `Interrupted` (sebep: recovery sonrası etkinlik yok) döner.
**Kabul:** Canlı fake SSE event gönderen adopted child `Active` olur;
sessiz kalan adopted child sınırlı sürede `Interrupted` olur.

### Faz 2 — Runtime aktif-run uzlaştırma ve metin tabanı

**T2.1 — SSE reconnect'te ve gerekli aralıklarla transcript uzlaştırması.**
Runtime, v1 `Running` run'ları için (a) stream yeniden attach olduğunda ve
(b) uzun süre event gelmeyen run'larda `observe_turn`/transcript probe
çalıştırır. `Completed` görürse run'ı transcript'teki assistant metniyle
sonuçlandırır; `Waiting` görürse ask'leri geri yükler; `Indeterminate` ise
run'ı `Interrupted` yapar. Probe adapter kilidini uzun süre tutmamalı;
status/Stop'u bloklamamalı (mevcut a4c1dcb/047e17a kazanımlarını korur).
**Kabul:** SSE'den `Idle` kaçan fake v1 senaryosu kısa sürede `Completed`
olur; duplicate prompt gönderilmez; status/Stop çağrıları probe sırasında
gecikmez.

**T2.2 — Reattach edilen turn'ün metin tabanını doldurma.**
`reattach_recovery_run` sonrası `TurnTracker` boş kalır. Reattach edilen run
terminal olduğunda sonuç, boş tracker yerine adapter/turn gözleminden veya
transcript'ten okunan assistant metniyle yazılır. Run öncesi transcript
cursor'ı da trackere tohumlanır.
**Kabul:** Reattach → `Idle` senaryosunda `result` gerçek assistant metnidir;
bir daha asla boş `Completed` üretilmez.

**T2.3 — Sessizlik zaman aşımı (watchdog).**
`Active` diye reattach edilen veya SSE'si kopuk kalan run için etkinlik
zaman aşımı eklenir; süre dolarsa run `Interrupted` + görünür sebep olur.
SSE canlıyken uzun süren model düşünmesi ile bağlantısı kopmuş sessizliği
ayırt etmek için liveness bilgisi (`Connected`/son event zamanı) kullanılır.
**Kabul:** Hiç event üretmeyen reattach senaryosu belirlenen sürede
`Interrupted` olur; canlı SSE'li uzun turn yanlışlıkla kesilmez.

### Faz 3 — Stop / cancel'ı deterministik yapma

**T3.1 — Abort sonrası sınırlı doğrulama ve sonuçlandırma.**
`cancel_run` kaydı anında döner (mevcut davranış). Worker abort'u çağırır,
sonucu kaydeder ve ardından transcript/status probe'u ile durur ya da
turn'ün durduğunu doğrular. Doğrulama gelirse veya kısa bir bekleme
sonunda hâlâ terminal/ask yoksa run `Cancelled` (abort hatası varsa
`error` alanında) olarak sonuçlanır. Kayıp `Idle` event'i Stop'u sonsuza
kadar bekletmez.
**Kabul:** Takılı/reattach edilmiş run'da Stop sınırlı sürede `cancelled`
olur, GUI `running` durumundan çıkar ve yeni prompt girilebilir; abort
hatası görünür olur; tekrarlanan cancel idempotent kalır.

**T3.2 — Kenar durumları.**
Zaten idle oturum, abort 404/5xx, transcript'te zaten tamamlanmış turn,
session silinmiş, prompt henüz gönderilmemiş cancel, hidden background run,
retirement ve clean shutdown sırasında cancel. Mevcut cancel-önceliği ve
prompt tekrarı yasağı korunur.
**Kabul:** Fake harness ve fake v1 HTTP testleriyle tüm kenar durumları
terminal sonuçlanır; `SPEC-turn-recovery.md`'deki "cancel wins" kuralı
ihlal edilmez.

### Faz 4 — Politika, görünürlük ve dokümantasyon

**T4.1 — v1 recovery politikasını yazılı hale getirme.**
`SPEC-turn-recovery.md` ve `AGENTS.md` recovery bölümü, v1 için kanıt
kuralları ve sınırlı bekleme süresiyle güncellenir. Kullanıcıya gösterilen
sebepler (`Recovered run ... interrupted (...)`) netleştirilir; yeni bir
door komutu/alanı eklenmesi gerekmez. Gerekirse v1 auto-reattach'i kapatmak
için ayar yerine güvenli varsayılan uygulanır.
**Kabul:** Spec ve kod aynı kuralları anlatır; kullanıcı "Running" yerine
bir sebep gördüğünde ne olduğunu anlayabilir.

**T4.2 — Varsayılan harness notu.**
OpenCode v2'nin yetkili `/api/session/active` tabanlı çözümü mevcut
(`e6bf438`); v1 varsayılanı ancak yukarıdaki düzeltmelerle güvenli olur.
Kullanıcı isterse v2'ye geçiş önerisi ayrıca değerlendirilir; plan kapsamında
varsayılan değiştirilmez.
**Kabul:** Karar ve gerekçe spec'e bir not olarak eklenir.

### Faz 5 — Test, doğrulama ve Windows kabul

**T5.1 — Adapter birim testleri.** T1.1 tablosundaki tüm gözlem durumları
`FakeV1Http` ile; transcript `time.completed`, unfinished tool, ask,
adopted/fresh ayrımı.
**Kabul:** `cargo test --locked -p warp-agent-core` içindeki v1 testleri
yeşil.

**T5.2 — Runtime entegrasyon/proses testleri.** Fake v1 SSE/HTTP ile:
host restart + tamamlanmış transcript → `Completed`; adopted child canlı
kalır → doğru metinle tamamlanır; SSE `Idle` kaybı → poll ile `Completed`;
sessiz reattach → süre sonunda `Interrupted`; takılı run'da cancel →
`Cancelled`; clean stop/shutdown ve duplicate prompt yok. Windows
`mid_turn_probe` benzeri fake child adoption testi eklenir.
**Kabul:** `cargo test --locked -p warp-agent-core` ve `-p warp-agent`
yeşil; `cargo clippy --locked --all-targets -p warp-agent -p warp-agent-core -- -D warnings`
ve `cargo fmt --all --check` temiz.

**T5.3 — Manuel Windows kabul senaryosu.**
1. OpenCode v1 ile uzun süren bir prompt başlat.
2. GUI'yi oturum sürerken kapat; host/opencode PID'lerini not et.
3. GUI'yi aç: ya cevap tamamlanmış görünmeli ya da en geç seçilen sınır
   içinde görünür `interrupted` sebebi olmalı; sessiz `Running` kalmamalı.
4. Takılı görünen bir run'da Stop: sınırlı sürede `cancelled`/durmuş
   görünmeli, yeni prompt kabul edilmeli.
5. Aynı workspace'te yeni session'ın cevabı etkilenmemeli.
**Kabul:** Adımlar log + ekran görüntüsü/çıktı ile kaydedilir; eski hata
tekrar üretilemez.

## Dosyalar (muhtemel)

- `crates/warp-agent-core/src/harness/opencode.rs` — v1 gözlem/pull, adopted/fresh ayrımı
- `crates/warp-agent-core/src/harness/observation.rs` — gerekirse kanıt alanları
- `crates/warp-agent-core/src/oc.rs` — v1 transcript/ask/status HTTP yardımcıları
- `crates/warp-agent-core/src/runtime/service.rs` — recovery reattach, poll/watchdog, cancel settlement
- `crates/warp-agent-core/src/runtime/turns.rs` — transcript tohumlama / sonuç metni
- `crates/warp-agent-core/src/recovery/reconcile.rs` — politika kararları
- `spec/SPEC-turn-recovery.md` — v1 kanıt/sınır kuralları
- `crates/warp-agent-core/src/harness/opencode.rs` testleri, `tests/recovery_probe.rs`, `mid_turn_probe.rs` benzeri proses testleri

## Riskler ve önlemler

| Risk | Etki | Önlem |
|---|---|---|
| Transcript poll adapter mutex'ini tutup Stop/status'u bloklar | Yüksek — "Stop yanıtsız" geri döner | Kısa timeout, kilit dışında hazırlık, nonblocking/first-try; a4c1dcb ve 047e17a davranışlarını testle koru |
| Canlı ama uzun düşünen turn'ü erken kesmek | Orta — iş kaybı | Sadece reattach/recovery veya SSE kopukluğunda sıkı watchdog; canlı SSE'de uzun timeout; sebep görünür |
| Recovery'nin yanlışlıkla prompt tekrarı göndermesi | Yüksek — çift yan etki | Poll yalnızca transcript kanıtıyla sonuçlandırır; `continue`/`resubmit` kararları spec'teki sınır ve cancel kontrollerinden geçer |
| v1 sunucu sürümleri arasında API farkı (`/session/status` 404, alan adları) | Orta | Özellik tespiti + eksik uçta güvenli `Indeterminate`; sürüm matrisi testi |
| Gizli/background/external oturumlara dokunmak | Yüksek — sözleşme ihlali | Yalnızca runtime-owned run'lar; hidden/external filtreleri korunur, test edilir |
| Sözleşme değişikliği | Orta | Yeni door komutu/alanı yok; yalnızca mevcut state/error alanları |

## Checkpoint'ler

- **C0 (Faz 0 sonu):** Kanıt paketi H1–H4'ten birini doğruladı; kırmızı testler mevcut.
- **C1 (Faz 1 sonu):** v1 gözlem tablosu testlerle yeşil; fresh child asla sessiz `Active` üretmiyor.
- **C2 (Faz 2 sonu):** SSE `Idle` kaybı ve sessiz reattach senaryoları terminal sonuçlanıyor; recovery metni doğru.
- **C3 (Faz 3 sonu):** Stop her senaryoda sınırlı sürede sonuçlanıyor; yeni prompt kabul ediliyor.
- **C4 (Faz 5 sonu):** Tüm testler/clippy/fmt yeşil; Windows manuel kabul adımları geçti.

## Verilen kararlar

1. **Kanıt yolu:** önce tanı logları eklendi; bir sonraki takılmada loglardan
   zaman çizelgesi çıkarılacak. Loglarda prompt/transcript yoktur.
2. **Süreler:** Stop için 20 sn sınırlı settle; reattach edilen veya aktif
   run için 60 sn sessizlik penceresi; probe aralığı 2 sn.
3. **Teslim:** tam çözüm tek sette uygulandı.
4. **Fresh child:** yarım kalan turn güvenli `interrupted` + görünür sebep
   ("harness restarted; the recovered turn is incomplete...") üretir.

## Uygulama özeti (2026-12-24)

- **Tanı logları:** `recover_run` kararı/gözlemi, `reattach_recovery_run`,
  v1 stream attach/adopt/start, interrupt sonucu, bounded cancel settle ve
  stall watchdog sonuçları yapısal olarak loglanır; prompt/transcript metni
  yazılmaz.
- **v1 `observe_turn`:** bounded transcript/soru çağrıları; transcript'te
  prompt sonrası tamamlanmış, tool part'ı olmayan son assistant mesajı
  `Completed` kanıtıdır; pending permission/question `Waiting`; fresh child
  `busy` durumunu yok sayar ve yarım turn'ü güvenli `Indeterminate` yapar;
  adopted child canlı `busy` ise `Active` olur. Soru listesi çekilebilirliği
  ayrıca raporlanır.
- **v1 `probe_active_turn`:** canlı aktif run için transcript terminal kanıtı
  `Completed`, `busy` `Active`, `idle` + kayıtlı prompt `IdleWithPrompt`,
  bilinmeyen `Indeterminate`; HTTP çağrıları 3 sn bounded'a alındı.
- **Runtime watchdog:** başarılı send / recovery prompt / reattach / recovered
  waiting sonrası run başına bounded probe; iki ardışık aynı terminal probe
  gerçek assistant metniyle `completed` sonuçlar; 60 sn aktivite yoksa
  interrupt + `interrupted`; `Waiting` ask'leri sessizlik sayılmaz.
- **Bounded cancel:** abort sonrası probe ile erken doğrulama veya 20 sn
  sınırında `cancelled` settlement; abort hatası `error` alanında korunur;
  interrupt RPC'si 5 sn ile sınırlandı; instance yoksa hemen settle.
- **Spec/AGENTS:** `spec/SPEC-turn-recovery.md` ve `AGENTS.md` v1 kanıt
  kuralları, canlı uzlaştırma, sessizlik sınırı ve bounded cancel ile
  güncellendi.
- **Test:** v1 adapter birim testleri (tamamlanmış/yarım transcript, fresh
  stale busy, pending question, idle, missing), runtime probe/cancel/stall/
  reattach testleri eklendi. `cargo test --locked -p warp-agent-core`,
  `cargo test --locked -p warp-agent`, clippy ve fmt yeşil.
- **Kalan:** Windows'ta gerçek OpenCode v1 ile T5.3 manuel kabul testi ve
  takılma anında log/kanıt paketinin toplanması.

## Takip (2026-12-28): Stop/Steer gecikmesi ve kapat-aç devamlılığı

Kullanıcı geri bildirimi: Stop hâlâ her zaman çalışmıyor, Steer hemen
olmuyor, uygulama tamamen kapatılıp açılınca turn kaldığı yerden devam
etmekte zorlanıyor. Yapılan düzeltmeler:

- **v1 abort artık kilit tutmuyor:** `interrupt` `/session/{id}/abort`
  çağrısını 4 sn kendi timeout'uyla yapar; kabul edilen abort oturumun
  önbellekli `Busy` durumunu ve yerel ask'lerini temizler, eski send
  POST'unun hata üretmesini engeller (send epoch'u).
- **Hızlı cancel settlement:** interrupt kabul edildiyse cancel, 2 ardışık
  probe veya 2 sn onay penceresinde `cancelled` olur; probe'u olmayan
  adapter'lar da artık bounded wait sonunda kapanır. Accept edilmeyen
  interrupt için 20 sn sınırı korunur; abort hatası `error` alanında kalır.
  Cancel, `Disconnected`/`Exited`/sunucu hatasına karşı kazanır; kapanan
  run'ın ask'leri geri çekilir.
- **Gönderilmemiş run'da Stop anında:** hazırlık/oturum oluşturma sırasında
  iptal edilen run beklemeden `cancelled` olur; yarıda oluşturulan oturum
  emekliye ayrılır. GUI'de taslak ilk prompt'u için de Stop görünür ve
  çalışır.
- **GUI bayat run/kuyruk düzeltmeleri:** terminal run'a `cancel`
  gönderilmez, harness interrupt'a düşülür; `cancelled:false` yanıtı
  fallback yapar. Busy reddi önceki run'ın "superseded" işaretini ve steer
  niyetini geri alır. Terminal çerçeve açık tile yokken de running/kuyruk
  durumunu temizler. Durable nonterminal run ve erken Busy status'u GUI'de
  running/Stop durumunu doğru tutar. Geç Busy, terminal run'a bağlı oturum
  satırını bir sonraki follow-up'ı reddettirmez.
- **v1 restart devamlılığı:** Fresh v1 child'da kayıtlı prompt + terminal
  cevap yok, yarım tool/assistant error yok ve `/question` cevabı biliniyorsa
  gözlem `IdleWithPrompt` olur; runtime aynı oturuma tek bir continuation
  prompt'u gönderir. Ara adımın `completed_ms`'i terminal kanıt sayılmaz.
- **GUI açılış sınırı:** host recovery sırasında opencode v1'in 60 sn'lik
  soğuk açılışı için GUI startup beklemesi 120 sn'ye çıkarıldı.

Spec/AGENTS bu davranışlarla güncellendi. Windows manuel kabulü hâlâ
kullanıcı tarafından yapılmalı; kalan risk: v1 sunucusunun restart sonrası
oturumu kalıcı busy bırakması (upstream) ve recover sırasında sessiz kalan
adopted child için sınırlı doğrulama penceresinin henüz eklenmemesi.
