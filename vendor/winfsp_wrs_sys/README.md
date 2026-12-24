# winfsp_wrs_sys, changed

Copy of `winfsp_wrs_sys` 0.4.1 from <https://github.com/Scille/winfsp_wrs>, published
under the MIT license by its authors.

Changes: the functions are linked by the name of the DLL (`raw-dylib`), and the build
script that looked for an installed WinFsp is gone. Dyskova can therefore be built on a
computer without WinFsp. At run time WinFsp is loaded from its own installation.
