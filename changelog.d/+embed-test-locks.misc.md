The `packsetd` embed tests hold `EMBED` for every read of
`PACKSET_EMBED` and `INSIDE_EMBED`, and encoder discovery takes its
directory list as an argument, so the tests no longer race on the
process environment.
