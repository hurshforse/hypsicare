# Reproducibility check

Two builds of the same `git archive HEAD` export in different directories, same SOURCE_DATE_EPOCH, via packaging/build-release.sh.

| binary | build 1 | build 2 | same |
|---|---|---|---|
| hypsicare | `8838dc03640901c13a8c6bc779e24cdf50a2a7f21a424d27e727de49ecadd83b` | `8838dc03640901c13a8c6bc779e24cdf50a2a7f21a424d27e727de49ecadd83b` | yes |
| hypsicared | `49435a9f6c6ebee1176e8e0c8d60dfc07cff8d24853d112549f05b9d9c3128d6` | `49435a9f6c6ebee1176e8e0c8d60dfc07cff8d24853d112549f05b9d9c3128d6` | yes |
| hypsicare-mcp | `3233a0d7ec5bc85e06e62d2bf8d71c7e2a70e9e5596b73cf2e8446e53b69fdb2` | `3233a0d7ec5bc85e06e62d2bf8d71c7e2a70e9e5596b73cf2e8446e53b69fdb2` | yes |
| hypsicare-helper | `2983237c5fdf27765b3348a46c64d9110ba6853f2c6a947270df45a66ed8598f` | `2983237c5fdf27765b3348a46c64d9110ba6853f2c6a947270df45a66ed8598f` | yes |

Commit `b668aca7c2773d363288f89e46063f43d4024ac3`. Both builds ran on the same host, user and CARGO_HOME, so this shows the build does not depend on the checkout path, not that another machine produces the same bytes.

Result: bit-identical.
