# Warp Agent inceleme raporu

Tarih: 2027-01-01. İncelenen ağaç: `75b1df0` ve üzerindeki commit edilmemiş `open-session` değişikliği.

## Nasıl incelendi

- 9 ayrı subagent kodu ve MD'leri okudu: runtime, OpenCode v1, OpenCode v2, door/host/CLI, store çekirdeği, store politikaları, tile UI, pencere/ayarlar UI, spec uyumu.
- **✔** işareti: ilgili kodu ayrıca ben de açıp baktım, anlatılan davranışın dayandığı kod orada. İşaretsiz maddeler yalnızca subagent'ın kod takibine dayanıyor.
- **(denenmeli)** işareti: sonuç, OpenCode sunucusunun veya gpui'nin davranışına da bağlı. Düzeltmeden önce canlı denenmeli.
- Uygulama canlı çalıştırılmadı. Hiçbir hata ekranda yeniden üretilmedi. Renk, hizalama ve taşma gibi görsel konulara ekranda bakılmadı. Windows yolları yalnızca okundu.

### Test ve lint kapısı

| Kontrol | Sonuç |
|---|---|
| Sürüm kontrolü, `cargo fmt` (iki paket) | geçti |
| `cargo clippy` (core) | geçti |
| `cargo clippy` (uygulama) | incelemede 2 hatayla kaldı; **düzeltildi**, şimdi geçiyor |
| Testler | incelemede 891, ilk düzeltmelerden sonra 894, son halde 910 geçti; 0 kaldı |
| Derleme | geçti |

Testlerin hepsi geçtiği halde aşağıdaki hatalar var. İncelenen birkaç örnekte neden aynı: test, gerçek akışın bir adımını atlıyor veya sahte veriye sunucunun göndermediği bir alanı ekliyor.

## MD'lerden anladığım hedef

- Birçok kodlama ajanı sohbetini yan yana, klasörlere göre gruplu gösteren bir masaüstü penceresi.
- İşin sahibi arka plandaki `warp-agent-cli` host'u. Pencere yalnızca istemci; kapanması işi durdurmaz, kaybetmez.
- Her prompt kalıcı bir iştir: bir kez kabul edilir, iki kez gönderilmez, çökmeden sonra sınırlı denemeyle sürdürülür. İptal her zaman kazanır.
- İzinler politikaya göre otomatik verilebilir. Sorular asla otomatik cevaplanmaz.
- Flow oturumları Flow'a aittir. Station'ın gizli işleri görünmez; yalnızca izin ve soruları görünür.
- Bilinmeyen veya kopmuş durum kullanıcıya adıyla söylenir, sessizce yutulmaz.

Mimari bu hedefe uygun. Sorunlar en çok dört yerde toplanıyor: **kopma sonrası toparlanma**, **bir işin bittiğine karar verme**, **izin/soru kartları**, **her durum güncellemesinde baştan kurulan sidebar**.

---

## 1. Öncelikli bulgular

### A. İş kaybı, çift çalışma, yanlış yerde çalışma

**1. Kuyruktan giden mesajdan sonra sohbet sonsuza kadar "Running" kalıyor** ✔ — **DÜZELTİLDİ**
[src/store/runtime.rs:1897](src/store/runtime.rs), [1419](src/store/runtime.rs)
Ajan çalışırken mesaj kuyruğa alınır veya Steer yapılırsa, önceki iş "yerini yenisi aldı" diye işaretleniyor. O işin "bitti" bildirimi bu yüzden kayda geçmeden atlanıyor ve sonraki her durum güncellemesi sohbeti yeniden Running yapıyor. Yeni mesajlar kuyrukta kalıyor.
Düzeltme: bitiş bilgisini erken dönüşten önce kaydet; yerini yenisi almış işleri "aktif" sayma.

**2. Otomatik tekrar denemenin sınırı yok, yanlış mesajı da gönderebiliyor** ✔ — **DÜZELTİLDİ**
[src/store/runtime.rs:3889](src/store/runtime.rs), [src/store/chat_flow.rs:658](src/store/chat_flow.rs)
Her deneme sayacı 0'dan başlatıyor, bu yüzden 3 deneme sınırına hiç ulaşılmıyor. Arada kuyruktan mesaj gittiyse, tekrar edilen o mesaj oluyor.
Düzeltme: sayacı ve tekrarlanacak mesajı denemeyle birlikte taşı; Stop zamanlayıcıyı iptal etsin.

**3. Bağlantı gönderim anında koparsa aynı iş iki kez çalışabiliyor** ✔ — **DÜZELTİLDİ**
[src/store/runtime.rs:787](src/store/runtime.rs), [3908](src/store/runtime.rs)
Host mesajı kabul etmiş olsa bile pencere "Prompt was not accepted" deyip metni geri koyuyor. Yeniden gönderince yeni bir kimlikle ikinci iş başlıyor. `SPEC-agent-app.md:92-94` bunun tersini söylüyor.
Düzeltme: kopma ve zaman aşımını "bilinmiyor" say; aynı kimlikle sorgula veya yeniden gönder.

**4. OpenCode v2'de yavaş kalan istek ikinci kez gönderiliyor** ✔ — **DÜZELTİLDİ**
[opencode_v2.rs:302-331](crates/warp-agent-core/src/harness/opencode_v2.rs)
Yalnızca bağlantı kurulamadığında değil, her gönderim hatasında istek tekrarlanıyor. Zaman aşımında prompt veya shell komutu iki kez çalışabilir.
Düzeltme: GET dışındaki istekleri yalnızca bağlantı hiç kurulamadıysa tekrarla; prompt'a sabit kimlik ver.

**5. Stop'a basıldıktan sonra mesaj yine de gönderilebiliyor** ✔ — **DÜZELTİLDİ**
[opencode.rs:1224-1310](crates/warp-agent-core/src/harness/opencode.rs), [service.rs:1339](crates/warp-agent-core/src/runtime/service.rs)
İki ayrı neden var. v1 gönderim görevi, göndermeden önce iptal edilip edilmediğine bakmıyor. Runtime'daki iptal bayrağı da canlı değil, kopyalanmış nesneden okunuyor. Sonuç: "cancelled" görünen sohbette ajan dosya değiştirmeye devam ediyor.
Düzeltme: tek ortak bayrak; her gönderimden hemen önce kontrol.

**6. Olay akışı bir kez koparsa bütün v2 işleri "failed" oluyor** ✔ — **DÜZELTİLDİ**. Kopma artık "yeniden bağlanıyor" demek; servis 10 denemede de dönmezse iş "failed" oluyor
[opencode_v2.rs:1813](crates/warp-agent-core/src/harness/opencode_v2.rs), [service.rs:2384](crates/warp-agent-core/src/runtime/service.rs)
Bütün klasörlerdeki v2 işleri aynı anda düşüyor, oysa sunucu çalışmayı sürdürüyor. Cevap "failed" görünen işin altına akıyor. `SPEC-turn-recovery.md:180` "akış kopması süreç ölümü değildir" diyor.
Düzeltme: yalnızca süreç ölümü işi bitirsin; kopmada yeniden bağlan ve durumu sunucudan doğrula. 7. maddeyle birlikte yapılmalı.

**7. v2'de bitiş olayı kaçarsa iş sonsuza kadar çalışıyor görünüyor** ✔ — **DÜZELTİLDİ**. Bağlanınca ve iş sürerken sonuç servisin kendi kaydından okunuyor
[interface.rs:98](crates/warp-agent-core/src/harness/interface.rs)
Kaçan olayları yakalayan canlı kontrol yalnızca v1'de yazılmış. v2 "desteklenmiyor" döndürüyor ve izleyici kapanıyor.

**8. Geçici veya önemsiz hatalar işi "failed" yapıyor** ✔ (sunucu davranışı denenmeli) — **AÇIK, karar gerek**: oturumsuz hatanın işleri düşürmesini `harness_death_and_server_errors_settle_active_runs` testi bilerek sabitliyor. Diğer iki parça sunucu davranışına bağlı
[service.rs:2392](crates/warp-agent-core/src/runtime/service.rs), [opencode_v2.rs:1952](crates/warp-agent-core/src/harness/opencode_v2.rs), [opencode.rs:1801](crates/warp-agent-core/src/harness/opencode.rs)
- Oturum kimliği olmayan hata (örneğin bozuk bir SKILL.md) o klasördeki bütün aktif işleri düşürüyor.
- v2'de sunucunun kendisinin tekrar deneyeceği adım hatası işi bitiriyor.
- v1'de bağlam dolunca yapılan otomatik sıkıştırma hata sayılıyor.

**9. Aynı metin ikinci kez gönderilince eski cevapla "completed" olabiliyor** ✔ — **DÜZELTİLDİ**
[observation.rs:24-53](crates/warp-agent-core/src/harness/observation.rs)
"devam et" gibi tekrar eden mesajlarda eşleştirme gönderim zamanına bakmıyor. Çökme sonrası yeni mesaj sessizce kayboluyor, eski cevap sonuç diye yazılıyor.
Düzeltme: birebir metin eşleşmesine de zaman sınırı koy.

**10. Kesilen v2 işi "completed" olarak kaydediliyor** ✔ — **DÜZELTİLDİ**. Kesilen iş artık "failed" ve nedeniyle kaydediliyor; "interrupted" değil, çünkü harness olayında öyle bir sonuç yok
[opencode_v2.rs:1938](crates/warp-agent-core/src/harness/opencode_v2.rs)
Servis kapanması veya TUI'den kesme, normal bitişle aynı sayılıyor. CLI ve Flow yarım cevabı başarı olarak okuyor.

**11. Cevaplanmamış soru, ikinci yeniden başlatmada atlanıyor** ✔ — **DÜZELTİLDİ**
[service.rs:2050](crates/warp-agent-core/src/runtime/service.rs), [5667](crates/warp-agent-core/src/runtime/service.rs)
"Cevap bekliyor" diye kurtarılan iş, gelen ilk olayla "running" oluyor. Bir sonraki başlatmada ajana "devam et" gönderiliyor. Bu, "cevaplanmamış soruyu geçme" kuralını bozuyor.

**12. Fork ve taslaklar yanlış klasörde çalışabiliyor** ✔ — **KISMEN**: fork klasörü, model ve ajanı taşıyor. Taslağın klasörü K5 kararını bekliyor
[src/store/chat_flow.rs:824](src/store/chat_flow.rs), [src/store/mod.rs:1520](src/store/mod.rs)
Gönderilmemiş sohbetin klasörü saklanmıyor, o an sidebar'da seçili klasör kullanılıyor. B projesindeki sohbeti A seçiliyken fork'larsan ajan A'da çalışır. Model ve ajan seçimi de taşınmıyor.
Düzeltme: klasörü taslak açılırken taslağa yaz.

**13. CLI'de `--workspace .` yanlış klasöre gidebiliyor** ✔ — **DÜZELTİLDİ** (CLI ve açılışta). Door göreli yolu hâlâ kabul ediyor: bunu sabitleyen bir test var, kural uygulamalar arası sözleşme
[actions.rs:215](src/bin/warp-agent-cli/actions.rs), [door.rs:1327](crates/warp-agent-core/src/door.rs), [src/startup.rs:292](src/startup.rs)
Göreli yol, komutu yazdığın klasöre göre değil host'un ilk başlatıldığı klasöre göre çözülüyor. İkinci kez `warp-agent .` çalıştırınca da aynı sorun var.
Düzeltme: yolu gönderen taraf mutlak yola çevirsin; door göreli yolu reddetsin.

### B. Kopma ve yeniden bağlanma

**14. Host durdurulup yeniden başlatılınca açık pencere ölü kalıyor** ✔ — **DÜZELTİLDİ**
[src/store/runtime.rs:2573](src/store/runtime.rs), [1100](src/store/runtime.rs)
Pencere bir daha bağlanmıyor ve hiçbir şey söylemiyor. Hata `last_runtime_error` alanına yazılıyor ama hiçbir ekran onu okumuyor.
Düzeltme: "Runtime durdu" bandı, Reconnect düğmesi ve yeni host için pasif yoklama.

**15. Kaçan olaylar için "yeniden oku" sinyali yok sayılıyor** ✔ — **DÜZELTİLDİ**
[src/store/runtime.rs:1124](src/store/runtime.rs), [door.rs:273](crates/warp-agent-core/src/door.rs)
Host'un tamponu 16 mesajlık. Taşınca `subscribe-overflow` gönderiyor, pencere bunu işlemiyor. Takılı "running", eksik izin kartı ve eksik satırların olası bir nedeni. Station ve Flow bu sinyali işliyor.

**16. Her yeni parçada cevabın tamamı yeniden gönderiliyor** ✔
[opencode_v2.rs:2086](crates/warp-agent-core/src/harness/opencode_v2.rs), [opencode.rs:1703](crates/warp-agent-core/src/harness/opencode.rs)
AGENTS.md yalnızca yeni kısmın gideceğini söylüyor ama bu yazılmamış. Uzun cevapta trafik karesel büyüyor ve 15. maddeyi besliyor.

**17. Yeniden bağlanınca açık sohbetler tazelenmiyor** ✔ — **DÜZELTİLDİ**
[src/store/runtime.rs:1135](src/store/runtime.rs)
Kopma sırasında üretilen metin ve araç satırları, sohbet kapatılıp açılana kadar görünmüyor.

**18. Host kapalıyken sohbete saniyede yaklaşık 4 kırmızı not ekleniyor** ✔ — **DÜZELTİLDİ**
[src/store/runtime.rs:2533](src/store/runtime.rs), [src/client.rs:84](src/client.rs)

**19. Tek bir `accept()` hatası door'u kalıcı kapatıyor** ✔ — **DÜZELTİLDİ**
[door.rs:407](crates/warp-agent-core/src/door.rs)
Host yaşamaya ve kilidi tutmaya devam ediyor ama kimse bağlanamıyor. Kurtarmak için süreci elle öldürmek gerekiyor.

**20. 8 MiB'ı aşan tek mesaj bütün bağlantıyı düşürüyor** — **DÜZELTİLDİ**. Sığmayan istek reddediliyor, bağlantı kalıyor. Uzun geçmişte en eski eklerin içeriği çıkarılıyor; metin tek başına 8 MiB'ı aşarsa sohbet hâlâ açılmaz, ama hata veriyor
[door.rs:633](crates/warp-agent-core/src/door.rs), [src/store/mod.rs:2766](src/store/mod.rs)
Büyük bir ekran görüntüsü yapıştırmak veya çok uzun bir sohbeti açmak yeterli. Yapıştırılan görselde boyut sınırı yok.

### C. İzin ve soru kartları

**21. Cevaplanan izin kartı "sending…" yazısında kalıyor** ✔ — **DÜZELTİLDİ**
[src/store/permissions.rs:143](src/store/permissions.rs), [213](src/store/permissions.rs)
Cevap ulaşıyor ama kart güncellenmiyor ve ne karar verildiği görünmüyor.

**22. Düzenleme izninde diff görünmüyor** ✔ — **DÜZELTİLDİ**
[src/store/permissions.rs:25-46](src/store/permissions.rs), [src/store/runtime.rs:2287](src/store/runtime.rs)
Host diff'i ve komut metnini gönderiyor, kart bu alanları okumuyor. Değişikliği görmeden onaylıyorsun.

**23. İki izin kartı varken alttakinin düğmeleri çalışmıyor** ✔ (tıklama davranışı denenmeli) — **DÜZELTİLDİ**
[src/ui/tile.rs:3398](src/ui/tile.rs)
Bütün kartların düğmeleri aynı kimliği paylaşıyor. Flow ekranında da aynı sorun var ([src/ui/flow.rs:610](src/ui/flow.rs)).

**24. Stop'tan sonra izin kartı hayalet olarak kalıyor** ✔ — **DÜZELTİLDİ**
[service.rs:2526](crates/warp-agent-core/src/runtime/service.rs)
Sohbet "Needs you" demeye devam ediyor. v2'de bir sonraki mesaj da takılıyor.

**25. v2'deki birçok soru cevaplanamıyor** ✔ (sunucu doğrulaması denenmeli) — **DÜZELTİLDİ**, canlı sunucuda denenmedi
[opencode_v2.rs:1526](crates/warp-agent-core/src/harness/opencode_v2.rs), [src/store/permissions.rs:366](src/store/permissions.rs)
Seçeneğin değeri yerine etiketi gidiyor. Çoklu seçimde tek seçim liste yerine düz metin oluyor. Sayı ve evet/hayır alanları da metin olarak gidiyor. Sunucu reddederse ajan bloklu kalıyor.

**26. Uygulamanın izin ayarı senin `deny` kurallarını ezebilir** (denenmeli)
[oc.rs:22](crates/warp-agent-core/src/oc.rs)
v1'e `bash: "ask"` enjekte ediliyor ✔. Bu, OpenCode ayarındaki `"rm *": "deny"` gibi bir kuralın yerine geçerse otomatik izin onu onaylayabilir. OpenCode'un iki ayarı nasıl birleştirdiği denenmedi. Güvenlik konusu olduğu için ilk denenecek madde bu.

**27. Flow'un izinleri uyarı veriyor ama kartına ulaşılamıyor**
[src/store/runtime.rs:2224](src/store/runtime.rs)
Kart, sidebar'da görünmeyen bir sohbete park ediliyor ve Flow adımı bekliyor. Karar gerekiyor (bölüm 3, K1).

### D. Görünür UI hataları

**28. Araç çıktısı ve hata metni hiç görünmüyor** ✔ — **DÜZELTİLDİ**
[src/store/runtime.rs:4421-4449](src/store/runtime.rs)
`state` adlı ikinci değişken gelen veriyi gölgeliyor, sonraki satırlar çıktıyı boş nesnede arıyor. Birkaç satırlık düzeltme, etkisi çok büyük.

**29. Canlı v2 araç satırlarının adı hep "tool"** ✔ — **DÜZELTİLDİ**
[opencode_v2.rs:2135](crates/warp-agent-core/src/harness/opencode_v2.rs)
OpenCode 2.7.0 adı `session.tool.input.started` olayında gönderiyor, adaptör bu olayı işlemiyor. Test verisine sunucunun göndermediği `name` alanı eklendiği için test geçiyor.

**30. Her durum güncellemesi sidebar'ı baştan kuruyor** ✔ — **DÜZELTİLDİ**
[src/store/runtime.rs:1442](src/store/runtime.rs), [src/store/sessions.rs:89](src/store/sessions.rs), [326](src/store/sessions.rs)
Tek kök neden, beş belirti:
- Yeniden adlandırma kutusu yazarken kapanıyor.
- Sohbet yaşları boş; "son kullanılan" ve "sabitlenen önce" sırası bozuk.
- Açık sohbeti olan klasör daraltılmış kalmıyor.
- Başlangıçtaki Restore/Ignore seçimi kendiliğinden yanıtlanıyor.
- Başka klasör seçtikten sonra sabitleme veya yeniden adlandırma, o klasörün sohbet listesini boşaltabiliyor.

**31. Kaldırılan klasör geri geliyor** ✔
[src/store/mod.rs:2657](src/store/mod.rs), [src/store/runtime.rs:1395](src/store/runtime.rs)
Kaldırma yalnızca pencerede yapılıyor, host bir sonraki güncellemede klasörü geri ekliyor. Çalışan ajanların sürdüğü de söylenmiyor.

**32. Sohbeti kapatınca yazılmış taslak kayboluyor** ✔ — **DÜZELTİLDİ**
[src/store/chat_flow.rs:184](src/store/chat_flow.rs)
Taslak yalnızca açık tile'lardan kaydediliyor, tile ise kaydetmeden önce siliniyor.

**33. Açık sohbet listesi geri yüklenmeden silinebiliyor** ✔ — **DÜZELTİLDİ**
[src/store/mod.rs:1263](src/store/mod.rs)
Yeni klasörle açmak veya sohbetler yüklenmeden çıkmak yeterli.

**34. Kuyruk şeridi açılınca kapanmıyor** ✔ — **DÜZELTİLDİ**
[src/ui/tile.rs:4569](src/ui/tile.rs)
Açıkken "hide" düğmesini taşıyan başlık hiç çizilmiyor.

**35. Menü açıkken Enter mesajı göndermiyor** ✔ — **DÜZELTİLDİ**
[src/ui/tile.rs:7054](src/ui/tile.rs)
Mesaj `@kelime` veya bilinmeyen `/komut` ile bitiyorsa hiçbir şey olmuyor. v2'de dosya araması desteklenmediği için her `@` böyle.

### E. Ayarlar ve Flow ekranı

**36. Tek geçersiz sayı, sonraki bütün ayar kayıtlarını engelliyor** ✔ — **DÜZELTİLDİ**
[src/ui/settings.rs:128](src/ui/settings.rs), [runtime/settings.rs:108](crates/warp-agent-core/src/runtime/settings.rs)
Örnek: en az süre en çok süreden büyükse. Ekran yeni değerleri gösteriyor, hata mesajı Ayarlar'ın arkasındaki sohbete yazılıyor.

**37. Açık Ayarlar sayfası başka yerden yapılan değişikliği geri alıyor** ✔ — **DÜZELTİLDİ**
[src/ui/window.rs:6129](src/ui/window.rs)

**38. Her ayar değişikliği MCP sunucularına bağlan/kes komutu gönderiyor** ✔
[src/store/mod.rs:2949](src/store/mod.rs)
CLI veya Flow ile kapatılan MCP, alakasız bir ayar değişince geri açılıyor.

**39. `mcp_set` ile kapatılan MCP, v1'de geri açılmıyor** ✔
[opencode.rs:1544](crates/warp-agent-core/src/harness/opencode.rs)
Durum çalışan sunucudan değil ayar dosyasından okunuyor, kapatılan sunucu "kapalı" görünmüyor.

**40. Varsayılan ajan olarak "(default build)" seçilince bu etiket gerçek ajan adı diye kaydediliyor** ✔ (v2 sonucu denenmeli) — **DÜZELTİLDİ**
[src/ui/window.rs:6511](src/ui/window.rs), [src/ui/settings.rs:178](src/ui/settings.rs)

**41. Flow'da "Abandon" onay sormadan çalışıyor** ✔ — **DÜZELTİLDİ**
[src/ui/flow.rs:998](src/ui/flow.rs)
Pause'un hemen yanında. Warp Flow'un kendisi aynı işlem için onay istiyor.

**42. Flow'da Enter yanlış soruyu cevaplayabiliyor** ✔ — **DÜZELTİLDİ**
[src/ui/flow.rs:257](src/ui/flow.rs)
İmleç yalnızca sıra numarası tutuyor. Yeni bir iş gelip liste kayarsa Enter başka sorunun cevabını gönderiyor.

### F. Süreç temizliği

**43. Çökmeden sonra kalan OpenCode süreçleri temizlenmiyor** ✔ — **DÜZELTİLDİ**. Yalnızca host'un kaydettiği süreçler; kayıtsız eski süreçler init altında değilse yine kalır
[oc.rs:1588](crates/warp-agent-core/src/oc.rs)
Temizlik yalnızca parent'ı PID 1 olan süreçlere bakıyor. Bu makinede öksüz süreçler `systemd --user`'a bağlanıyor. `doctor` da bunları göstermiyor.
Düzeltme: kayıtlı süreç kimliklerini kanıt olarak kullan.

---

## 2. Orta ve düşük öncelikli bulgular

### Runtime ve recovery
| # | Bulgu | Yer |
|---|---|---|
| 44 | Yeniden başlatmadan sonra arkasında iş olmayan oturumların "çalışıyor" işareti hiç temizlenmiyor | service.rs:2777 |
| 45 | Disk yazma hatası bir işi veya izni kalıcı takılı bırakabiliyor | service.rs:5233, 7273 |
| 46 | Her olayda bütün durum iki kez kopyalanıyor; geçmiş büyüdükçe yavaşlıyor | service.rs:1326 ✔ |
| 47 | Alt ajanın izni çökme veya kopma sonrası geri gelmiyor, üst sohbet sonsuza kadar bekliyor | service.rs:5565, opencode.rs:651 |
| 48 | Karantinadaki oturumu iş bittikten sonra kimse kontrol etmiyor, `SessionBusy` kalıyor | service.rs:5206 |
| 49 | Gizli arka plan oturumu kısa süre sidebar'da görünebiliyor; silinemezse sunucuda kalıyor | service.rs:8048 |
| 50 | `389c52d` öncesi sürümün kabul edilmemiş işi, parmak izi değiştiği için kayboluyor | runtime/state.rs:568 |
| 51 | Kilitli bir harness bütün otomatik izin sayaçlarını durduruyor | service.rs:6391 |
| 52 | GUI ve wand idempotency kimliği PID ile sayaçtan oluşuyor; tekrar ederse yeni mesaj sessizce yutuluyor ✔ — **DÜZELTİLDİ** | src/store/runtime.rs:3908, service.rs:4057 |

### OpenCode v1
| # | Bulgu | Yer |
|---|---|---|
| 53 | Akış kopukken hatayla biten iş "running" kalıyor | opencode.rs:79, 1079 |
| 54 | `/compact` daha başlamadan "Context compacted." yazıyor | opencode.rs:1338, src/store/runtime.rs:2886 |
| 55 | Bazı çağrılar kilidi 60 saniyeye kadar tutuyor, Stop başarısız oluyor | oc.rs:2499, opencode.rs:621 |
| 56 | Bir klasörün yavaş girişi diğer klasörlerin başlamasını ve host'un kapanmasını bekletiyor | service.rs:6856 |
| 57 | OpenCode güncellenince devralınan süreç ölü sanılıyor | oc.rs:477 |
| 58 | npm kurulumunda yalnızca sarmalayıcı süreç öldürülüyor olabilir (denenmeli) | oc.rs:412 |
| 59 | Soru seçeneklerinin açıklamaları kullanıcıya ulaşmıyor | opencode.rs:2106 |
| 60 | Hız sınırı beklemesi "Working…" gibi görünüyor | opencode.rs:1792 |
| 61 | Oturum arama listesi 100 kayıtla sınırlı; daha eskisi "kayıp" sayılabiliyor | opencode.rs:754 |
| 62 | Düşük: mesajsız hatalar kayboluyor; başka yerde reddedilen izin "allowed once" yazılıyor; biten metinler bellekte kalıyor; `OPENCODE_SERVER_PASSWORD` ortamda varsa başlamayabilir; "login" geçen her log satırı başlatmayı uzatıyor | opencode.rs:1904, 725, 1664; oc.rs:236, 1908 |

### OpenCode v2 ve harness katmanı
| # | Bulgu | Yer |
|---|---|---|
| 63 | Kopma sonrası yeni metin eski metne yapışıyor, arası eksik kalıyor — **DÜZELTİLDİ** | opencode_v2.rs:1718 ✔ |
| 64 | Model veya ajan verilmeyen istek, başka harness'ın varsayılanlarını alıyor; takip mesajı oturumun modelini değiştirebiliyor | door.rs:1552 ✔ |
| 65 | Model ve ajan listesi projenin değil servisin varsayılan klasöründen geliyor | opencode_v2.rs:366, 569 |
| 66 | Ham MCP çağrıları klasörü dikkate almıyor | opencode_v2.rs:1155 |
| 67 | Harness'ı kapatmak yalnızca seçili klasörün sunucusunu durduruyor | src/store/mod.rs:2386 |
| 68 | "(default)" efor seçimi v2'de etkisiz | opencode_v2.rs:466 |
| 69 | Çıktı vermeden başarısız olan iş geçmişte görünmüyor | opencode_v2.rs:2239 |
| 70 | Tek kilit bütün klasörlere hizmet ediyor; takılan `opencode service` komutu hepsini bekletiyor | opencode_v2.rs:1242 |
| 71 | Hata metninde "404" geçmesi "oturum yok" sayılıyor — **DÜZELTİLDİ** | opencode_v2.rs:745 |
| 72 | Düşük: wand kod bloğunu bozabiliyor; `reply_form` eksik değeri boş cevap sayıyor; kaldırılan harness satırı ayar dosyasında kalıyor; harness kimlikleri kayıt dışında sabit yazılmış | prompt_optimize.rs:403, call.rs:211, persistence.rs:51, settings.rs:252 |

### Door, host, CLI
| # | Bulgu | Yer |
|---|---|---|
| 73 | `start` ve yeniden bağlanma 15 saniye bekliyor, kurtarma bundan uzun sürebiliyor | warp-agent-cli.rs:28 |
| 74 | CLI'nin 30 saniyelik sınırı beklediği işlemlerden kısa; `chat new --auto-send` tekrarında çift mesaj riski | read.rs:33 |
| 75 | `harness stop` ve `start` sessizce tek klasöre uygulanıyor | door.rs:1377 |
| 76 | Host başlarken `stop` "not running" diyor, sonra host açılıyor | warp-agent-cli.rs:488 |
| 77 | Harness olaylarında klasör bilgisi yok, hata yanlış klasörde görünüyor | door.rs:506, src/store/runtime.rs:1746 |
| 78 | Gizli oturumun alt ajanları görünebiliyor | service.rs:1244 |
| 79 | Aynı bağlantıdaki hızlı iki ayar kaydı ters sırada uygulanabiliyor | door.rs:834 |
| 80 | Düşük: kimliksiz bağlantı sınırı yok; bağlantı kayıtları temizlenmiyor ✔; `-` ile başlayan prompt reddediliyor; `start` başarısızlık nedenini gizliyor; dosya klasör diye kabul ediliyor; bayat port başlamayı engelleyebiliyor; `\| head` panikleyebilir; SIGHUP yakalanmıyor | door.rs:633, 413, 1332; actions.rs:106; host.rs:295, 524 |

### Commit edilmemiş `open-session` değişikliği
| # | Bulgu | Yer |
|---|---|---|
| 81 | Kendi sohbetin de "dış oturum" işaretleniyor; kuyruk, tekrar deneme, bitiş uyarısı ve geri yükleme kapanıyor ✔ — **DÜZELTİLDİ** | src/store/runtime.rs:3663 |
| 82 | İşaret hiç kaldırılmıyor; tile kapansa da olaylar işleniyor ✔ — **DÜZELTİLDİ** | src/store/mod.rs:479 |
| 83 | Gizli veya var olmayan oturum için de `ok` dönüyor — **DÜZELTİLDİ** | door.rs:1196 |
| 84 | Tile "pasif" ama mesaj kutusu açık, gönderince hata veriyor — **DÜZELTİLDİ** | src/store/runtime.rs:3621 |
| 85 | `SPEC-agent-ipc`, `SPEC-agent-app`, `docs/cli.md` ve README güncellenmemiş; ortak kit sabiti eklenmemiş — **DÜZELTİLDİ** | – |

### Store ve bildirimler
| # | Bulgu | Yer |
|---|---|---|
| 86 | Yeni sohbetin ilk turunda "done in", bitiş uyarısı ve otomatik tekrar yok | src/store/runtime.rs:3975 |
| 87 | Pencere kapanıp açılınca veya CLI'den başlayan işte bitiş uyarısı yok | src/store/streaming.rs:365 |
| 88 | Hatayla biten iş "finished" diye duyuruluyor ✔ — **DÜZELTİLDİ** | src/store/streaming.rs:171 |
| 89 | Otomatik izin başarısız olursa kullanıcı uyarılmıyor | src/store/runtime.rs:2088 |
| 90 | Bekleyen soru her tazelemede yeniden zil çalıyor — **DÜZELTİLDİ** (testi yok) | src/store/permissions.rs:264 |
| 91 | Bir harness'ın modellerini yenilemek diğerlerinin listesini boşaltıyor ✔ — **DÜZELTİLDİ** (testi yok) | src/store/runtime.rs:1718 |
| 92 | Harness değişince eski ajan seçili kalıyor; ajan listeleri karışıyor | src/store/chat_flow.rs:109, src/store/events.rs:109 |
| 93 | Reddedilen mesajın metni, kutuda başka yazı varsa kayboluyor — **DÜZELTİLDİ** (testi yok) | src/store/runtime.rs:881 |
| 94 | Re-prompt ve Edit, yazılmış taslağın üstüne yazıyor — **KISMEN**: Re-prompt taslağı geri koyuyor; Edit aynı | src/store/chat_flow.rs:522, 808 |
| 95 | Worktree hazırlanırken yazılanlar yarım gönderilebiliyor | src/store/chat_flow.rs:332 |
| 96 | Desteklenmeyen `ui.json` ilk kayıtta eziliyor; kural "dokunma" diyor ✔ — **DÜZELTİLDİ** | src/settings.rs:174 |
| 97 | Harness'ı kapatıp açmak taslakları siliyor | src/store/mod.rs:1254 |
| 98 | Alt ajanlar yanlış üst sohbetin altında listelenebiliyor ✔ — **DÜZELTİLDİ** (testi yok) | src/store/runs.rs:510 |
| 99 | Flow cevap vermezse ekran süresiz donuk kalıyor; 10 saniyelik sınır tanımlı ama kullanılmıyor ✔ — **DÜZELTİLDİ** (testi yok) | src/flow.rs:80 |
| 100 | Dosya okuma ve `ui.json` yazma arayüz iş parçacığında; büyük dosya bırakınca pencere donuyor ✔ | src/store/mod.rs:2795, 1217 |
| 101 | Host'tan öğrenilen klasörler kaydedilmiyor, yıldızı ve açık sohbetleri kayboluyor — **DÜZELTİLDİ** | src/store/runtime.rs:1395 |
| 102 | Ayar kayıtları sıra dışı dönerse yeni değişikliği geri alabiliyor | src/store/runtime.rs:168 |

### Sohbet tile'ı
| # | Bulgu | Yer |
|---|---|---|
| 103 | Yazılan özel cevap, seçilen seçeneklerin yerine sessizce geçiyor ✔ — **DÜZELTİLDİ** (testi yok) | src/store/items.rs:217 |
| 104 | Sohbet kapatılıp açılınca gizli kalan eski özel cevap gönderilebiliyor — **DÜZELTİLDİ** | src/store/runs.rs:57 |
| 105 | Öneri menüsü kısa tile'da kesiliyor ve tıklamayı alta geçiriyor | src/ui/tile.rs:8182 |
| 106 | "Jump to latest" sabit 150 px; mesaj kutusunun üstüne binebiliyor | src/ui/tile.rs:7678 |
| 107 | Trackpad ile kaydırma model/efor seçimini hızla atlatıyor | src/ui/tile.rs:1315 |
| 108 | Yüklenen veya yüklenemeyen sohbet, boş yeni sohbet gibi görünüyor | src/ui/tile.rs:7561 |
| 109 | İzin ve sorular klavyeyle cevaplanamıyor | src/ui/tile.rs:3398, 3760 |
| 110 | İkinci araç çağrısı gelince açık detaylar kapanıyor — **DÜZELTİLDİ** | src/ui/tile.rs:449 |
| 111 | Her tuş vuruşu bütün tile'ı yeniden çiziyor | src/ui/tile.rs:8190 |
| 112 | Düşük: çözülen soruda seçilen cevap kayboluyor ✔; yeni mesajın saati yok ✔; yapıştırılan görsel hep PNG sayılıyor ✔; detay önbelleği boşuna siliniyor; kilitli seçenekler tıklanabilir görünüyor | permissions.rs:345, runtime.rs:3944, mod.rs:2766, tile.rs:7183, 3760 |

### Pencere, sidebar, Flow ekranı
| # | Bulgu | Yer |
|---|---|---|
| 113 | Ctrl+N veya sohbet açma sonrası imleç mesaj kutusuna gelmiyor — **DÜZELTİLDİ** | src/store/chat_flow.rs:81 |
| 114 | Ayarlar açıkken Ctrl+N/Ctrl+W görünmeyen sohbet açıp kapatıyor — **DÜZELTİLDİ** | src/ui/window.rs:1389 |
| 115 | Çöp kutusuna çift tık sohbeti kalıcı siliyor; onay durumu zaman aşımına uğramıyor — **DÜZELTİLDİ** | src/ui/window.rs:4216 |
| 116 | Sağ tık menüsü pencere dışına taşabiliyor, Escape kapatmıyor | src/ui/window.rs:1470 |
| 117 | Yeniden adlandırmada Escape iptal etmiyor; Enter sonrası kısayollar ölüyor — **DÜZELTİLDİ** | src/ui/window.rs:1640 |
| 118 | Dar pencerede Ctrl+K ve sidebar düğmesi görünür bir şey yapmıyor | src/ui/window.rs:1207 |
| 119 | Odaklı sohbet kapanınca sidebar hâlâ onu gösteriyor | src/store/chat_flow.rs:184 |
| 120 | Son harness'ı kapatma sessizce başarısız oluyor — **DÜZELTİLDİ** | src/ui/window.rs:5692 |
| 121 | Sunucu sağlığı yalnızca büyütme simgesinin rengiyle anlatılıyor | src/ui/window.rs:2263 |
| 122 | Flow cevabına çift tık iki istek gönderiyor; durum satırı yanlış olabiliyor — **KISMEN**: çift tık düzeltildi | src/ui/flow.rs:605 |
| 123 | Flow bağlantı hatası hep "not running" diyor — **DÜZELTİLDİ** | src/ui/flow.rs:399 |
| 124 | Açılış 120 saniyeye kadar penceresiz bekleyebiliyor; hata ekranında düğme yok | src/startup.rs:26, 310 |
| 125 | Düşük: lisans penceresi klavyeyle kapanmıyor; "need attention" sayıları uyuşmuyor; klasör adıyla arama worktree sohbetlerini gizliyor; pencere boyutu saklanmıyor; kısayol listesi istisnaları söylemiyor; çizim sırasında `hyprctl` çalışıyor | src/ui/window.rs:1567, 3034, 3343, 2263; src/lib.rs:158; src/shortcuts.rs:23 |

---

## 3. Senin karar vermen gereken konular

MD'ler bu noktalarda birbiriyle çelişiyor veya niyeti açık bırakıyor.

| # | Soru | Bugünkü kod | Önerim |
|---|---|---|---|
| K1 | Flow'un izinleri otomatik onaylansın mı? `SPEC-agent-ipc` hayır, `SPEC-flow-client` evet diyor. | Onaylıyor | Otomatik onay sürsün. Kapalıyken izinler görünür bir "dış izinler" alanına düşsün |
| K2 | "Remove workspace" ne demek: gizle mi, sil mi? | Kısa süre gizliyor | Kalıcı gizle; klasör yeniden açılınca geri gelsin |
| K3 | Açılışta sohbetler otomatik mi gelsin, sorulsun mu? | Otomatik, ama soru da çiziliyor | Otomatik; Restore/Ignore şeridini kaldır |
| K4 | Canlı metin parça parça mı gitsin? AGENTS.md evet diyor. | Her seferinde tamamı | Önce güncellemeleri birleştir (örneğin 50 ms), sonra gerçek parça akışı |
| K5 | Taslağın klasörü sidebar seçimiyle değişsin mi? Koddaki yorum bunu bilinçli diyor. | Değişiyor | Değişmesin; klasör taslakta saklansın |
| K6 | `mcp_set enabled:true` senin elle kapattıklarını da açsın mı? | v2'de açıyor | Yalnızca kendi kapattığını açsın |
| K7 | Kullanıcının durdurduğu v2 servisini her istek yeniden başlatsın mı? | Başlatıyor | Yalnızca mesaj gönderme veya açık başlatma |
| K8 | ADR-0015 kabul edilmiş halde yerinde değiştirilmiş, kural "değiştirme, yenisini yaz" diyor. | Değiştirildi | Yeni bir ADR yaz |

**Verilen kararlar (2027-01-02):**

- K1: Flow izinleri otomatik onaylanmaya devam etsin; otomatik onay kapalıyken görünür bir "dış izinler" alanına düşsün.
- K2: "Remove workspace" klasörün sohbetlerini kalıcı silsin. Onay, sohbet ve sabitlenmiş sohbet sayısını yazsın; sabitlenenler de silinsin; çalışan ajan durdurulup silinsin.
- K3: Açılışta sohbetler sorulsun; Restore'a basılınca açılsın.
- K4: Canlı metinde önce güncellemeler yaklaşık 50 ms'de bir birleştirilsin; gerçek parça akışı sonraya.
- K5: Taslak, açıldığı klasörde kalsın.
- K6: Toplu MCP açma yalnızca toplu kapatmanın kapattıklarını açsın.
- K7: Durdurulan v2 servisini yalnızca mesaj gönderme veya açık başlatma açsın.
- K8: ADR-0015 kabul edilmiş haline dönsün, değişiklikler yeni ADR'ye yazılsın.
- 8: Oturumu belli olmayan hata uyarı olsun, çalışan işleri düşürmesin.

Yalnızca metin düzeltmesi gerekenler:
- Taslakta slash komut akışı `SPEC-agent-app.md:104, 272` içinde eski halde.
- Modelsiz wand davranışı `SPEC-prompt-wand.md:112` ile aynı belgenin 38. ve 125. satırlarında çelişiyor.

---

## 4. Sağlam bulunan kısımlar

- Kimlik doğrulama, token dosyası izinleri, yalnızca yerel bağlantı.
- Değişikliğin belleğe geçmeden önce diske yazılması ve hata olursa geri alınması (istisna: 45. madde).
- Pencere kapanınca işin sürmesi, tek pencere kuralı, ikinci açılışın klasörü devretmesi.
- Dış oturumların host tarafında korunması ve soruların otomatik cevaplanmaması.
- Sessizlik yüzünden iş kesilmemesi.
- Başlık çubuğu sürükleme alanı, diff çizimi, prompt geçmişi sınırları, UTF-8 güvenliği.
- Paylaşılan v2 servisinin hiçbir zaman öldürülmemesi.

---

## 5. Durum ve kalan sıra

Düzeltilen maddeler yukarıda işaretli. İlk grup `fix/audit-findings` dalında commit edildi (`ce7ab22`); 6, 7, 20, 37, 43, 63 ve gönderim anındaki hata `e5f94e7` ile commit edildi. Hiçbiri canlı uygulamada denenmedi.

**Testin kanıtladıkları:** 1, 3, 4, 5 (v1 kısmı), 6, 7, 9, 11, 15, 17, 20, 24, 37, 43, 63, 96, gönderim anındaki hata, Flow'da basılı Enter ve Stop'un bekleyen tekrarı iptal etmesi. Düzeltme bozulunca bu testler düşüyor.

**Testi olan ama bozularak denenmeyenler:** 5 (runtime bayrağı), 10, 13 (yol çevirme), 25, 36, 40, 122 (çift tık).

**Kendi testi olmayanlar:** 12, 14, 18, 19, 30, 32, 33, 35, 42, 52, 88, 90, 91, 93, 94, 98, 99, 103. Flow'da aynı adlı iki issue'nun testi var, ama kimlik düzeltmesi olmadan da geçiyor.

Kalanlar:

1. **Güvenlik denemesi:** 26. Makinede yalnızca OpenCode v2 kurulu; v1 gerekiyor.
2. **Senin kararın:** K1–K8 ve onlara bağlı 12 (taslak), 16, 27, 31, 38, 39; ayrıca 8.
3. **`open-session`:** 81–85.
4. Tabloda işaretsiz kalan orta ve düşük maddeler.

**Yük altında ara sıra düşen testler giderildi.**

| Test | Önce (400 koşu) | Sonra (400 koşu) | Neden |
|---|---|---|---|
| `run_prompt_is_immediate_durable_idempotent_and_queryable_across_reconnect` | 74 | 0 | Testin kendi kurulumu: sahte harness'ta ikinci iş için oturum kalmıyordu. İptal cevabı doğruydu |
| `a_follow_up_error_without_busy_fails_the_run` | 10 | 0 | Gerçek hata: istem alındıktan hemen sonra gelen hata yok sayılıyor, iş "running" kalıyordu |

### Üçüncü tur (2027-01-02, henüz commit yok)

- **Kararlar uygulandı:** K1–K8 ve 8. madde. K8 için ADR-0015 kabul edilen metnine döndü; 0016 ve 0017 yazıldı.
- **Düzeltilen maddeler:** 8, 38, 39, 71, 81–85, 101, 104, 110, 113, 114, 115, 117, 120, 123.
- **Kısmen:** 92 (harness değişince ajan sıfırlanıyor, listeler hâlâ karışık), 112 (yapıştırılan görselin türü ve yeni mesajın saati düzeldi).
- **Testi olmayanlar:** 92, 104, 112, 114, 115, 117, 120, 123. Gerçek pencerede de denenmediler.
- **Sınır (K6):** Toplu MCP kapatma kaydı host'la birlikte yaşar. Host yeniden başlarsa "aç" bütün kapalı sunucuları açar.
- **Kalan küçük maddeler:** 59, 64–68, 86, 87, 89, 94 (Edit), 95, 97, 100, 102, 105–109, 111, 116, 118, 119, 121, 122 (durum satırı), 124, 125.
- **26** için OpenCode v1 gerekiyor. `open-session` sabiti warp-suite deposunda ayrıca eklenmeli.
