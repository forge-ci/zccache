# Results

Measured on a loaded 16-core Linux host, release build, 7 iterations, medians of on-CPU thread time (`persist-formats-bench 7`).
Synthetic but realistically shaped inputs; sizes are the encoded sizes.


### depgraph snapshot

| codec | encode ms (CPU) | decode ms (CPU) | size MiB | decode vs bincode |
|---|---:|---:|---:|---:|
| bincode 1 (fixint) | 511.0 | 533.2 | 274.3 | +0% |
| prost (incl. domain conversion) | 1664.3 | 1076.5 | 247.4 | +102% |
| prost (wire structs only) | 647.4 | 918.5 | 247.4 | +72% |
| bitcode (derive) | 610.2 | 448.4 | 222.7 | -16% |
| postcard | 459.8 | 490.6 | 225.4 | -8% |

### artifact index.bin

| codec | encode ms (CPU) | decode ms (CPU) | size MiB | decode vs bincode |
|---|---:|---:|---:|---:|
| bincode 1 (fixint) | 103.0 | 129.8 | 74.3 | +0% |
| prost (incl. domain conversion) | 282.1 | 197.9 | 50.9 | +52% |
| prost (wire structs only) | 109.0 | 183.5 | 50.9 | +41% |
| bitcode (derive) | 123.6 | 89.2 | 38.7 | -31% |
| postcard | 70.4 | 159.1 | 49.4 | +23% |

### fscache metadata snapshot

| codec | encode ms (CPU) | decode ms (CPU) | size MiB | decode vs bincode |
|---|---:|---:|---:|---:|
| bincode 1 (fixint) | 192.0 | 339.6 | 169.5 | +0% |
| prost (incl. domain conversion) | 543.9 | 508.7 | 160.6 | +50% |
| prost (wire structs only) | 152.4 | 414.0 | 160.6 | +22% |
| bitcode (derive) | 131.7 | 89.2 | 148.1 | -74% |
| postcard | 138.9 | 248.7 | 149.0 | -27% |
