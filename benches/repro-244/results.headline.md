# Headline run: every row of the second pull request's results table ("This PR" is that pull request)

| Row | `main` | This PR | This PR / `main` | `main` within 5% |
|---|---:|---:|---:|---|
| `unionint` 300,000 | 50.147 ms | 28.828 ms | 0.5749 | yes |
| `unionint` 1,000,000 | 176.099 ms | 120.352 ms | 0.6847 | yes |
| `typeint` 300,000 | 46.217 ms | 37.560 ms | 0.8127 | yes |
| `typeint` 1,000,000 | 164.622 ms | 117.270 ms | 0.7124 | yes |
| `refint` 300,000 | 49.792 ms | 34.986 ms | 0.7091 | 2 of 3 |
| `refint` 1,000,000 | 174.488 ms | 107.260 ms | 0.6147 | yes |
| `unionobj1` 300,000 | 179.724 ms | 94.958 ms | 0.5284 | yes |
| `unionobj1` 1,000,000 | 561.711 ms | 384.878 ms | 0.6838 | yes |
| `nullrefarr` 300,000 | 81.910 ms | 25.439 ms | 0.3082 | 2 of 3 |
| `nullrefarr` 1,000,000 | 202.159 ms | 106.869 ms | 0.5297 | yes |
| `numunion` 300,000 | 55.812 ms | 34.133 ms | 0.6153 | yes |
| `numunion` 1,000,000 | 193.697 ms | 137.783 ms | 0.7113 | yes |
| `widearr` 300,000 | 49.563 ms | 25.127 ms | 0.5070 | yes |
| `widearr` 1,000,000 | 174.706 ms | 107.767 ms | 0.6180 | yes |
| `refobj10` 100,000 | 293.766 ms | 233.962 ms | 0.7977 | yes |
| `refobj10` 300,000 | 938.273 ms | 693.256 ms | 0.7386 | yes |
| `objinline` 50,000 | 135.636 ms | 112.331 ms | 0.8257 | yes |
| `objref` 50,000 | 145.918 ms | 116.453 ms | 0.7968 | yes |
| `objunion` 50,000 | 152.220 ms | 116.096 ms | 0.7595 | yes |
| `objinline-1` 250,000 | 112.988 ms | 66.166 ms | 0.5825 | yes |
| `wideobj` 100,000 | 21.034 ms | 23.720 ms | 1.1193 | yes |
| `wideplain` 200,000 | 21.994 ms | 8.748 ms | 0.3884 | yes |
| `code2nokw` 1,000 | 109.075 ms | 0.718 ms | 0.0065 | 2 of 3 |
| `code2nokw` 2,000 | 401.641 ms | 1.430 ms | 0.0036 | 2 of 3 |
| `nullrefint` 300,000 | 64.924 ms | 42.558 ms | 0.6502 | yes |
| `nullrefint` 1,000,000 | 213.936 ms | 142.761 ms | 0.6651 | yes |
| `nullrefobj` 300,000 | 192.520 ms | 145.044 ms | 0.7534 | yes |
| `nullrefobj` 1,000,000 | 578.244 ms | 421.845 ms | 0.7286 | yes |
| `strorref` 300,000 | 205.260 ms | 144.615 ms | 0.7084 | yes |
| `strorref` 1,000,000 | 624.419 ms | 422.609 ms | 0.6818 | yes |
| `fieldnullref` 300,000 | 324.860 ms | 292.899 ms | 0.9049 | yes |
| `fieldnullref` 1,000,000 | 1,035.702 ms | 998.679 ms | 0.9663 | yes |
| `taggedref` 300,000 | 193.294 ms | 252.933 ms | 1.3075 | yes |
| `taggedref` 1,000,000 | 576.981 ms | 1,013.295 ms | 1.7560 | yes |
| `refobj` 300,000 | 170.645 ms | 95.285 ms | 0.5549 | yes |
| `refobj` 1,000,000 | 536.524 ms | 383.448 ms | 0.7132 | 2 of 3 |
| `inlinenullobj` 300,000 | 165.892 ms | 95.602 ms | 0.5768 | yes |
| `inlinenullobj` 1,000,000 | 583.641 ms | 386.884 ms | 0.6626 | yes |
| `typeint` 100,000 | 10.968 ms | 7.619 ms | 0.6871 | 1 of 3 |
| `typeint` 500,000 | 74.024 ms | 40.101 ms | 0.5396 | yes |
| small: one-int schema-load | 2,186.014 ns | 2,492.849 ns | 1.1380 | yes |
| small: one-int validate | 209.335 ns | 164.585 ns | 0.7862 | yes |
| small: one-int parse+validate | 1,427.862 ns | 1,430.595 ns | 1.0010 | yes |
| small: three-scalars schema-load | 3,435.713 ns | 4,270.669 ns | 1.2524 | yes |
| small: three-scalars validate | 447.379 ns | 356.168 ns | 0.7996 | yes |
| small: three-scalars parse+validate | 2,295.270 ns | 2,226.822 ns | 0.9749 | yes |
| small: schemars-like schema-load | 11,792.047 ns | 14,952.370 ns | 1.2692 | yes |
| small: schemars-like validate | 1,973.745 ns | 1,887.489 ns | 0.9514 | yes |
| small: schemars-like parse+validate | 6,197.177 ns | 6,099.245 ns | 0.9890 | yes |
