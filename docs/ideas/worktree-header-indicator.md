# Worktree kimliği sohbet başlığında

## Problem Statement

**HMW:** Bir sohbetin hangi worktree'de çalıştığını, başka ekran açmadan başlıktan tek bakışta anlamak ve o checkout'a dönebilmek nasıl sağlanır?

Bugün worktree içinde başlayan bir sohbetin başlığında yalnızca workspace adı
görünüyor (`task-09` gibi). Sohbetin aslında bir linked worktree'de çalıştığı
ve hangi branch'in checkout'u olduğu hiçbir yerde yazmıyor; kullanıcı yanlış
checkout'ta çalıştığını fark edemiyor.

## Recommended Direction

Worktree içinde çalışan sohbetlerde başlığın ikinci satırı:

**`warp-flow › worktree · task/09-history-back-wiring`**

- Repo adı daha sönük kalır; `worktree` etiketi ve branch adı okunur kalır.
- Branch soldaki repo adından sonra gelir ve dar başlıkta önce repo kısalır.
- Satıra tıklanınca worktree'nin **tam yolu** panoya kopyalanır. Üzerine
  gelince tam yolu ve “Copy worktree path” tooltip'i görünür; kopyalanınca
  branch ikonu bir saniyeliğine onay işaretine döner.
- Normal sohbetlerde ikinci satır mevcut workspace adı olarak kalır.
- Bilgi `effective workspace → worktree probe` üzerinden türetilir; `Chat here`
  ile açılan worktree'ler ve composer toggle'ının oluşturduğu worktree'ler
  aynı yoldan beslenir. Henüz probe gelmediyse workspace adına düşülür.

Kimlik `WorktreeIdentity { repo, branch, path }` olarak store'da çözülür; UI
thread'inde git çalıştırılmaz. Çizim tarafı `src/ui/tile.rs` başlığının ikinci
satırında (`tile-workspace`) yapılır.

## Confirmed Decisions

- **Konum:** Başlığın ikinci satırı.
- **İfade:** `repo › worktree · branch`.
- **Tıklama:** Yalnızca tam yolu kopyalar; açılır menü veya “klasörü aç”
  aksiyonu yoktur. Worktree'yi açmak/geri dönmek için yan menüdeki worktree
  satırı kullanılmaya devam eder.
- **Kısa/ince tile'lar:** İkinci satır orada tasarım gereği gizli kalır; başlığa
  ayrı bir worktree işareti eklenmez.
- **Normal sohbetler:** Değişmez.

## Key Assumptions to Validate

- [ ] **Repo + branch worktree'yi tanımlar** — gerçek
      `task/09-history-back-wiring` sohbetinde repo adının `warp-flow`, branch'in
      `task/09-history-back-wiring` göründüğü doğrulanır.
- [ ] **İki oluşturma yolu da kapsanır** — `Chat here` (Warp Station door'u) ve
      composer toggle'ı ile açılan sohbetler; probe gelmeden önce workspace adı
      fallback'i çalışır.
- [ ] **Kopyalama yeterli** — kullanıcı “geri dönmek” için tam yolu kopyalamayı
      yeterli bulur; açma beklentisi baskın çıkarsa sonraki adımda menü gerekir.
- [ ] **Taşma önceliği** — dar başlıkta repo kısalır, `worktree · branch`
      okunur kalır; iki/üç kolonlu tile genişliklerinde probe ile bakılır.
- [ ] **Kısa tile kabulü** — ikinci satırın kaybolduğu yüksekliklerde worktree
      bilgisi görünmez; kullanıcı bunu kabul etti.

## MVP Scope

**In:**
- Store'da `WorktreeIdentity` ve `tile_worktree_identity(tile_key)`:
  - session sohbeti → `effective_workspace_path` → worktree listesi;
  - draft → `draft_workspace` → worktree listesi;
  - `tile.worktree` ile yeni oluşturulmuş worktree için branch yedeği;
  - repo adı workspace adından, yoksa klasör adından.
- `TileSnap`'e worktree kimliği; başlığın ikinci satırında worktree sohbetleri
  için `repo › worktree · branch`.
- Tıklayınca panoya tam yol; tooltip'te tam yol ve aksiyon; bir saniyelik onay
  ikonu; erişilebilir `Button` rolü ve adı.
- Probe'lar: worktree kimliği, `Chat here` worktree'si, composer worktree'si,
  normal sohbetin değişmediği, kopyalama, kısa odada satırın gizlenmesi.

**Out:** açılır menü, klasörü açma, yan menüde gösterme, dirty durumu, worktree
kartı, prune/restore genişletmesi, `ui.json`'a yeni alan yazmak.

## Not Doing (and Why)

- **Worktree kartı / dirty durumu / prune** — “neredeyim” sorusunu yanıtlamak
  için gereksiz büyük.
- **Açılır menü (kopyala / klasörü aç / yan menüde göster)** — seçilen aksiyon
  yalnızca yolu kopyalamak; menü sonraki adıma kalır.
- **Yan menü düzenini değiştirmek** — worktree branch başlığı zaten orada.
- **Kısa/ince tile'da ayrı bir işaret** — ikinci satır orada tasarım gereği
  gizli.
- **`ui.json`'a yeni worktree alanı yazmak** — bilgi mevcut probe/workspace
  durumundan türetilebilir.

## Open Questions

- Uzun branch adlarında repo tamamen kaybolana kadar mı kısalsın, yoksa repo
  için bir alt sınır mı olsun? İlk uygulama repo'yu önce kısaltır.
