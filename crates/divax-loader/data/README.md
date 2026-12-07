# `nidmap.tsv`

One line per importable function or variable: `library<TAB>NID<TAB>name`.

Provenance: the public VitaSDK system-library NID database, flattened to this three-column form
(9,683 entries). It is checked in here because resolving an import NID to a symbol name is needed
at analysis time without requiring an external SDK download.

Only names of Sony's own system libraries are in it. Nothing here is game content, and no key
material is present.
