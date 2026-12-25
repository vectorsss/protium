# Measurements

Two real tables of 4G measurements, for the tests and as a first benchmark without a
download. They are not part of the package on crates.io.

**The MIT license of this repository does not cover these files.** Both are published by their
authors under the
[Creative Commons Attribution 4.0 International License](https://creativecommons.org/licenses/by/4.0/):
if you pass the files on, name the authors, link to the license and say what you changed.

| File | Rows × columns | What it is |
|---|---:|---|
| `ucc-4g.parquet` | 174,523 × 21 | 135 traces of a phone in the networks of two Irish operators, one row per second: position, signal, bit rates. On foot, in a car, bus and train, and without moving |
| `dtu-4g.parquet` | 22,877 × 28 | Signals of 4G cells around the campus of the Technical University of Denmark, received in a car with a radio scanner |

## `ucc-4g.parquet`

Darijo Raca, Jason Quinlan, Ahmed Zahran, Cormac Sreenan: *Beyond Throughput: a 4G LTE Dataset
with Channel and Context Metrics*, <https://doi.org/10.5281/zenodo.1219679>, CC BY 4.0.

Changes: the 135 CSV files of `LTE_Dataset.zip` are one Parquet table. The new first column
`trace` holds the name of the file that a row is from. Values given as `-` are null.

## `dtu-4g.parquet`

Jakob Thrane, Henrik Lehrmann Christiansen, Markus Greve Bech: *Technical University of Denmark
LTE drive test measurements*, IEEE Dataport, 2020, <https://doi.org/10.21227/keyt-8g44>,
CC BY 4.0.

Changes: the CSV file is a Parquet table. No value was corrected: latitudes such as
`55.782.605`, with two points, are as in the source, and therefore text. The table has all rows,
columns and values of the CSV file.

## Making the files again

`scripts/drive_tests.py --rebuild <dir>` writes both files from the CSV files of the sources.
With the versions in `scripts/requirements.txt` the result is the same, byte by byte. The
directory needs:

```text
<dir>/ucc/{bus,car,pedestrian,static,train}/*.csv     from LTE_Dataset.zip
<dir>/dtu.csv                                         from IEEE Dataport, needs an account
```
