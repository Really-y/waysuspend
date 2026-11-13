# waysuspend benchmark hesabatı

Müqayisə olunan versiyalar:

| Ad | Nədir |
|---|---|
| **xsuspender 1.1** | [xsuspender](https://github.com/kernc/xsuspender) — əvvəlki, yalnız X11 alət (C, libwnck) |
| **C prototip** | waysuspend-in ilk C prototipi |
| **waysuspend** | waysuspend 1.0 (Rust) |

**Mühit:** Intel Xeon @ 2.10 GHz, 4 nüvə, Linux 6.18, Ubuntu 24.04 konteyneri.
Kompozitorlar headless işlədilib: sway 1.9, labwc 0.7, KWin 5.27 (`--virtual`), Xvfb + openbox (X11).
Bütün versiyalar eyni maşında, eyni ssenari ilə ölçülüb. Xam data: [`results.json`](results.json).

---

## 1. Wayland-da real CPU qənaəti

Ssenari: CPU-nu 100% yükləyən test tətbiqi (`examples/wl_victim.rs --busy`) açılır, sonra fokus başqa pəncərəyə keçir.
Ölçü: test tətbiqinin növbəti **10 saniyədə** yandırdığı CPU vaxtı (bütün thread-lər, `utime + stime`).
Qayda: `suspend_delay = 1`, yəni ən yaxşı mümkün nəticə ≈ 1.0 s.

| Kompozitor | alətsiz | xsuspender 1.1 | C prototip | **waysuspend** |
|---|---|---|---|---|
| sway | 9.77 s | 9.95 s (çökür) | 1.41 s | **0.99 s** |
| labwc | 9.68 s | — | 0.77 s | **0.98 s** |
| KWin (KDE) | 9.79 s | — | 1.61 s | **0.98 s** |

**Nəticə:** xsuspender Wayland-da çökür (segfault, exit -11), ona görə qənaət 0%-dir.
Yeni versiyalar fokussuz tətbiqin CPU istifadəsini **~90%** azaldır. Rust versiyası hər kompozitorda nəzəri minimuma (1 s) bərabərdir.
C-2.0-dakı səpələnmə (0.77–1.61 s) GLib-in saniyəlik timer-lərinin birləşdirilməsindən gəlir.

## 2. Boş vəziyyətdə daemon-un öz xərci

Ssenari: pəncərələr açıqdır, heç bir qayda uyğun gəlmir, 30–60 saniyə gözlənilir.
Ölçü: daemon-un oyanma sayı (context switch), CPU vaxtı (`schedstat`) və yaddaşı (`VmRSS`).

### Real hal (UPower yoxdur, batareya sysfs-dən oxunur)

| Versiya | Oyanma / dəq | CPU / dəq | RSS |
|---|---|---|---|
| xsuspender 1.1 @ X11 | 60 | 5.71 ms | 66.9 MB |
| C prototip @ sway | 6 | 0.50 ms | 11.8 MB |
| **waysuspend @ sway** | **6** | **0.39 ms** | **4.3 MB** |

### Enerji vəziyyəti sabit olanda (UPower varsa belədir)

| Versiya @ sessiya | Oyanma / dəq | CPU / dəq | RSS |
|---|---|---|---|
| xsuspender 1.1 @ X11 | 60 | 5.13 ms | 67.1 MB |
| xsuspender 1.1 @ sway | **çökür** | — | — |
| C prototip @ X11 | 0 | 0 | 67.6 MB |
| **waysuspend @ X11** | **0** | **0** | **4.0 MB** |
| C prototip @ sway | 0 | 0 | 11.0 MB |
| **waysuspend @ sway** | **0** | **0** | **4.1 MB** |
| C prototip @ labwc | 0 | 0 | 11.0 MB |
| **waysuspend @ labwc** | **0** | **0** | **3.8 MB** |
| C prototip @ KWin | 0 | 0 | 11.8 MB |
| **waysuspend @ KWin** | **0** | **0** | **5.0 MB** |

**Nəticə:** xsuspender hər saniyə iki timer ilə oyanır (60/dəq). Yeni versiyalar yalnız ehtiyac olanda oyanır: UPower ilə 0, sysfs polling ilə 6/dəq.
Rust versiyası X11-də 67 MB əvəzinə 4 MB istifadə edir, çünki GTK/libwnck yüklənmir.

## 3. Gecikmə (latency)

Ssenari: 15 dəfə fokus testdən uzaqlaşdırılıb geri qaytarılır; vəziyyət `/proc` ilə 1 ms dəqiqliklə izlənir.
`suspend_delay = 1` olduğu üçün dayandırma üçün ideal göstərici 1000 ms-dir.

| Versiya @ sessiya | Dayandırma median | p95 | Səpələnmə | Bərpa median | p95 |
|---|---|---|---|---|---|
| xsuspender 1.1 @ X11 | 1249 ms | 1256 ms | 352 ms | 29.9 ms | 56.2 ms |
| C prototip @ X11 | 1249 ms | 1601 ms | 367 ms | 26.5 ms | 44.4 ms |
| **waysuspend @ X11** | **1024 ms** | **1036 ms** | **15 ms** | **23.9 ms** | **31.0 ms** |
| C prototip @ sway | 1292 ms | 1298 ms | 362 ms | 4.2 ms | 5.4 ms |
| **waysuspend @ sway** | **1004 ms** | **1009 ms** | **6 ms** | **4.4 ms** | **5.8 ms** |

**Nəticə:** Rust versiyası konfiqdə yazılan gecikməyə dəqiq əməl edir (səpələnmə 6–15 ms; əvvəl ~350 ms idi).
Fokus qayıdanda tətbiq Wayland-da ~4 ms-də davam edir. X11-də göstərici daha böyükdür, çünki ölçüyə `xdotool` vaxtı da daxildir.

## 4. Fokus hadisəsinin emalı xərci

Ssenari: iki pəncərə arasında fokus sürətlə dəyişdirilir (X11-də 200, sway-də 2000 dəfə).

| Versiya @ sessiya | Daemon CPU / hadisə |
|---|---|
| xsuspender 1.1 @ X11 | 112.5 µs |
| C prototip @ X11 | 106.2 µs |
| **waysuspend @ X11** | **16.4 µs** |
| C prototip @ sway | 27.0 µs |
| **waysuspend @ sway** | **2.9 µs** |

**Nəticə:** Rust versiyası hər fokus dəyişikliyini X11-də ~7x, Wayland-da ~9x ucuz emal edir.

## 5. Alt-proses ağacına siqnal göndərmə

Ssenari (`examples/bench_subtree.rs`): brauzerə bənzər ağac — kök proses + N uşaq, hər birinin bir nəvəsi.
Ölçü: bütün ağaca SIGSTOP və ya SIGCONT göndərmə vaxtı.
xsuspender hər səviyyə üçün `pgrep` prosesi işə salır; yeni versiya `/proc`-u bir dəfə oxuyur.

| Proses sayı | xsuspender 1.1 | **waysuspend** | Sürət |
|---|---|---|---|
| 1 | 3.8 ms | **0.32 ms** | 12x |
| 11 | 45.7 ms | **0.90 ms** | 51x |
| 41 | 200.7 ms | **2.27 ms** | 88x |
| 101 | 601.9 ms | **5.06 ms** | **119x** |

**Nəticə:** xsuspender brauzer kimi böyük tətbiqi dayandıranda daemon 0.6 saniyə bloklanırdı. İndi 5 ms çəkir.
Bu rəqəmə dayandırmadan əvvəl diskə yazılan crash-bərpa qeydi də daxildir.

## 6. Fokusdakı tətbiqin sürəti

Ssenari (`bench/foreground_bench.sh`, sway): arxa planda 8 CPU yükləyən tətbiq açıqdır (maşında 4 nüvə),
sizin işlədiyiniz tətbiq fokusdadır və CPU-ya ehtiyacı var.
Ölçü: fokusdakı tətbiqin 10 saniyədə gördüyü iş və aldığı CPU vaxtı. 3 təkrar.

| | alətsiz | **waysuspend ilə** |
|---|---|---|
| Görülən iş (10 s, 3 təkrarın ortası) | 714 milyon əməliyyat | **1628 milyon əməliyyat** |
| Fokusdakı tətbiqə düşən CPU | 4.4 s / 10 s (44%) | **8.8 s / 10 s (88%)** |
| Dayandırılan arxa plan tətbiqi | 0 / 8 | 8 / 8 |

**Nəticə:** arxa plandakı yüklü tətbiqlər dondurulanda fokusdakı tətbiq **~2.3x daha çox iş görür**,
çünki CPU-nu onlarla bölüşmür. Fərq arxa planda nə qədər iş olduğundan asılıdır:
arxa plan boşdursa qazanc yoxdur, nüvə sayından çox yüklü tətbiq varsa qazanc böyükdür.

---

## Yekun

| | xsuspender 1.1 | **waysuspend** |
|---|---|---|
| Wayland-da işləyir | ❌ | ✅ |
| Fokussuz tətbiqin CPU-su (Wayland) | 9.9 s / 10 s | **1.0 s / 10 s** |
| Boşda oyanma | 60 / dəq | **0–6 / dəq** |
| Yaddaş | 67 MB | **4–5 MB** |
| Fokus hadisəsi xərci (X11) | 113 µs | **16 µs** |
| Böyük tətbiqi dayandırma | 602 ms | **5 ms** |
| Fokusdakı tətbiqin sürəti (8 yüklü arxa plan tətbiqi, Wayland) | xsuspender işləmir | **2.3x** (alətsizə nisbətən) |

## Məhdudiyyətlər

- Headless mühitdə ölçülüb. Real masaüstündə mütləq rəqəmlər tətbiqlərdən asılıdır, nisbətlər isə oxşar olmalıdır.
- Real noutbukda batareya ömrü (saatla) ölçülməyib.
- Hyprland və niri benchmark-a daxil deyil: onlar canlı kompozitorda deyil, yalnız protokol mock-ları ilə test olunub.
- xsuspender 1.1 Wayland sessiyalarında çökdüyü üçün ölçülə bilməyib.

## Təkrarlamaq

```bash
cargo build --release --bins --examples
python3 bench/run_benchmarks.py --build target/release \
    --upstream /yol/xsuspender-1.1 [--c2 /yol/c-prototip] --out bench/results.json
./target/release/examples/bench_subtree 50 10
```

Lazım olan paketlər: `sway labwc kwin-wayland xwayland xvfb openbox xterm xdotool dbus`.
