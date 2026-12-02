# `nidmap.tsv`

One line per importable function or variable: `library<TAB>NID<TAB>name`.

Provenance: the VitaSDK NID database, flattened to this three-column form. It is the same table the
reference recompiler in `nativ/` carries (`decrypt/nidmap.tsv`, 9 683 entries); it is checked in here
because resolving an import NID to a name is needed at analysis time and the toolchain download is
not guaranteed to be present yet.

Only names of Sony's own system libraries are in it. Nothing here is game content, and no key
material is present.
