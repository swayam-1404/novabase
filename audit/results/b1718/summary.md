NovaDB's scan workload returns up to 20 documents. The SQL and MongoDB scan workloads count all matches.

### 1,000 records

| Engine | Load (s) | Index build (s) | Point read p50 (ms) | Indexed equality p50 (ms) | Indexed range p50 (ms) | Scan workload p50 (ms) | Update p50 (ms) | Delete p50 (ms) | p95 point | RSS (MB) | Disk (MB) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| novadb-server | 0.166 | - | 0.090 | 0.132 | 0.173 | 0.072 | 1.400 | 1.380 | 0.157 | 6.7 | - |
| novadb-server-indexed | 0.158 | 0.007 | 0.045 | 0.058 | 0.095 | 0.069 | 1.145 | 1.175 | 0.109 | 7.9 | - |
| sqlite | 0.002 | 0.001 | 0.004 | 0.011 | 0.020 | 0.032 | 0.023 | 0.032 | 0.005 | 25.1 | 0.1 |
| postgres | 0.021 | 0.012 | 0.090 | 0.099 | 0.098 | 0.155 | 0.114 | 0.086 | 0.144 | 26.0 | 8.1 |
| mongo | 0.024 | 0.050 | 0.296 | 0.383 | 0.412 | 0.982 | 0.391 | 0.375 | 0.531 | 138.6 | 0.0 |

### 10,000 records

| Engine | Load (s) | Index build (s) | Point read p50 (ms) | Indexed equality p50 (ms) | Indexed range p50 (ms) | Scan workload p50 (ms) | Update p50 (ms) | Delete p50 (ms) | p95 point | RSS (MB) | Disk (MB) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| novadb-server | 1.304 | - | 0.662 | 0.215 | 1.922 | 0.112 | 3.977 | 4.058 | 1.774 | 8.2 | - |
| novadb-server-indexed | 1.250 | 0.020 | 0.048 | 0.071 | 0.075 | 0.077 | 1.125 | 1.126 | 0.081 | 8.2 | - |
| sqlite | 0.016 | 0.006 | 0.004 | 0.019 | 0.020 | 0.289 | 0.024 | 0.033 | 0.005 | 25.8 | 0.9 |
| postgres | 0.235 | 0.031 | 0.119 | 0.143 | 0.139 | 1.031 | 0.146 | 0.096 | 0.228 | 26.0 | 9.4 |
| mongo | 0.062 | 0.093 | 0.282 | 0.377 | 0.417 | 3.603 | 0.410 | 0.335 | 0.494 | 142.4 | 0.0 |

### 100,000 records

| Engine | Load (s) | Index build (s) | Point read p50 (ms) | Indexed equality p50 (ms) | Indexed range p50 (ms) | Scan workload p50 (ms) | Update p50 (ms) | Delete p50 (ms) | p95 point | RSS (MB) | Disk (MB) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| novadb-server | 12.845 | - | 13.944 | 0.203 | 30.644 | 0.110 | 42.789 | 43.298 | 26.550 | 107.3 | - |
| novadb-server-indexed | 14.662 | 0.220 | 0.048 | 0.070 | 0.076 | 0.072 | 1.264 | 1.203 | 0.109 | 104.1 | - |
| sqlite | 0.189 | 0.111 | 0.005 | 0.020 | 0.020 | 3.118 | 0.032 | 0.033 | 0.006 | 33.5 | 9.2 |
| postgres | 2.064 | 0.147 | 0.091 | 0.171 | 0.097 | 6.286 | 0.133 | 0.088 | 0.156 | 26.0 | 21.9 |
| mongo | 0.546 | 0.572 | 0.302 | 0.377 | 0.428 | 26.096 | 0.394 | 0.378 | 0.516 | 180.6 | 0.0 |

### 1,000,000 records

| Engine | Load (s) | Index build (s) | Point read p50 (ms) | Indexed equality p50 (ms) | Indexed range p50 (ms) | Scan workload p50 (ms) | Update p50 (ms) | Delete p50 (ms) | p95 point | RSS (MB) | Disk (MB) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| novadb-server | 218.284 | - | 105.853 | 0.363 | 294.226 | 0.131 | 283.644 | 306.366 | 251.518 | 1023.2 | - |
| novadb-server-indexed | 199.547 | 1.884 | 0.054 | 0.092 | 0.092 | 0.079 | 1.414 | 1.280 | 0.126 | 1178.3 | - |
| sqlite | 2.305 | 1.674 | 0.008 | 0.020 | 0.021 | 33.026 | 0.070 | 0.035 | 0.009 | 119.9 | 74.2 |
| postgres | 20.741 | 0.947 | 0.102 | 0.213 | 0.101 | 54.127 | 0.150 | 0.089 | 0.158 | 25.9 | 146.6 |
| mongo | 5.246 | 5.694 | 0.321 | 0.410 | 0.392 | 263.866 | 0.584 | 0.476 | 0.595 | 457.2 | 17.0 |

### Throughput (load) documents/second

| Engine | 1K | 10K | 100K | 1M |
|---|---|---|---|---|
| novadb-server | 6031 | 7667 | 7785 | 4581 |
| novadb-server-indexed | 6339 | 8003 | 6820 | 5011 |
| sqlite | 500000 | 625000 | 529101 | 433839 |
| postgres | 47619 | 42553 | 48450 | 48214 |
| mongo | 41667 | 161290 | 183150 | 190621 |
| redis | - | - | - | - |
| duckdb | - | - | - | - |

### Point-read QPS by client threads

| Engine | Size | 1 | 4 | 8 | 16 |
|---|---|---|---|---|---|
| novadb-server | 1,000 | 5258 | 19273 | 23543 | 23507 (7 err) |
| novadb-server | 10,000 | 3401 | 4948 | 4594 | 6094 |
| novadb-server | 100,000 | 3483 | 3162 | 2865 | 1285 |
| novadb-server | 1,000,000 | 1396 | 2293 | - | - |
| novadb-server-indexed | 1,000 | 5128 | 18277 | 24811 | 32448 (7 err) |
| novadb-server-indexed | 10,000 | 7206 | 21027 | 32242 | 34987 |
| novadb-server-indexed | 100,000 | 6985 | 24970 | 35272 | 33563 |
| novadb-server-indexed | 1,000,000 | 2005 | 7822 | - | - |
| sqlite | 1,000 | 180038 | 266154 | 74869 | - |
| sqlite | 10,000 | 176798 | 241352 | 75765 | - |
| sqlite | 100,000 | 169813 | 257462 | 74926 | - |
| sqlite | 1,000,000 | 166076 | 259650 | 75308 | - |
| postgres | 1,000 | 9007 | 14870 | 12889 | - |
| postgres | 10,000 | 8901 | 14993 | 13000 | - |
| postgres | 100,000 | 9134 | 15027 | 12826 | - |
| postgres | 1,000,000 | 8966 | 14829 | 12824 | - |
| mongo | 1,000 | 2914 | 6164 | 5922 | - |
| mongo | 10,000 | 3145 | 6352 | 6131 | - |
| mongo | 100,000 | 3072 | 6217 | 5931 | - |
| mongo | 1,000,000 | 2956 | 6153 | 5959 | - |
