<p align="center"><img src=".github/readme/banner.pl.svg" alt="eos-base: Sterowniki i usługi systemowe E-OS" width="100%"></p>

![fork of: redox-os/base](.github/readme/fork.svg) ![license: MIT](.github/readme/license.svg) ![branch: eos-july](.github/readme/branch.svg)

[**E-OS**](https://gitlab.com/E-ForgeDev/e-os) · [**Upstream**](https://gitlab.redox-os.org/redox-os/base) · [**English**](README.md)

Wszystko, co działa między jądrem a pierwszym programem: `init`, sterowniki, sieć, terminale, dzienniki i RAID-1.

## Miejsce w systemie

```text
eos-bootloader → eos-kernel → eos-base → eos-orbital → eos-orbutils
```

## Co zmieniliśmy i dlaczego

| Obszar | Zmiana | Po co |
|---|---|---|
| USB | Huby działają, a zapisy na dyski USB są pełne i trwałe | Klawiatura za hubem i pendrive działają pewnie |
| Sieć | `igcd`, sterownik kart Intel I225, I226 i igb | Sieć przewodowa na nowszych płytach |
| Dyski | System plików może opróżnić pamięć podręczną dysku; uszkodzone tablice partycji i nietypowe rozmiary bloków są odrzucane z podaniem powodu | Zapisane pliki przetrwają zanik prądu, a zły dysk nie zatrzyma systemu |
| Klawiatura | Polski układ z prawym Altem | Można pisać ą, ę, ł i pozostałe znaki |
| Uprawnienia | Menedżer procesów sprawdza każde żądanie, a system plików w RAM szanuje właścicieli | Jedna osoba nie zmieni procesów ani plików innej |
| RAID-1 | Rozmiar macierzy wynika z dysków, a nie z jej opisu | Błędny opis nie spowoduje zapisu poza końcem dysku |

To najważniejsze zmiany. Wszystko, co dodaliśmy, jest w [historii gałęzi `eos-july`](https://gitlab.com/E-ForgeDev/eos-base/-/commits/eos-july).

## Budowa

Buduje je główne repozytorium jako część systemu, według [`recipes/core/base/recipe.toml`](https://gitlab.com/E-ForgeDev/e-os/-/blob/main/recipes/core/base/recipe.toml):

```sh
git clone https://gitlab.com/E-ForgeDev/e-os.git && cd e-os
bash scripts/eos-build.sh x86_64
```

## Sprawdzenie

```sh
./check.sh           # budowa dla x86_64
./check.sh --all     # wszystkie architektury
./check.sh --test    # uruchomienie systemu bazowego
```

## Więcej

[Szczegóły techniczne](docs/details.md) (po angielsku)

---

[Zgłoś lukę w zabezpieczeniach](https://gitlab.com/E-ForgeDev/e-os/-/blob/main/SECURITY.md) · MIT, jak upstream · Rozwijane na GitLabie, kopia na GitHubie
