# The C runtime of CMake projects that a build script compiles for MSVC.
#
# With policy CMP0091 a project ignores the /MT that the `cmake` crate puts into
# CMAKE_C_FLAGS and takes the default `MultiThreaded$<$<CONFIG:Debug>:Debug>DLL`.
# rustc links the release runtime in every profile, static with `+crt-static`,
# so CMake has to choose the same. Cargo passes the features of the target to
# build scripts, and those pass them on to CMake.
#
# `.cargo/config.toml` hands this file to the `cmake` crate.
if("$ENV{CARGO_CFG_TARGET_FEATURE}" MATCHES "(^|,)crt-static(,|$)")
  set(CMAKE_MSVC_RUNTIME_LIBRARY "MultiThreaded")
else()
  set(CMAKE_MSVC_RUNTIME_LIBRARY "MultiThreadedDLL")
endif()
