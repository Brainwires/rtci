# The libdatachannel driver of the comparison harness (benchmarks/compare/README.md).
# libdatachannel is fetched at the pinned release (v0.25.0, commit af4d275e) with its submodules
# (libjuice, usrsctp, libSRTP, plog) and linked statically; OpenSSL comes from the system
# (libssl-dev). Build: cmake -S . -B build -DCMAKE_BUILD_TYPE=Release && cmake --build build
cmake_minimum_required(VERSION 3.16)
project(bench-libdatachannel C CXX)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_EXTENSIONS ON)
if(NOT CMAKE_BUILD_TYPE)
	set(CMAKE_BUILD_TYPE Release)
endif()

include(FetchContent)
set(NO_WEBSOCKET ON CACHE BOOL "" FORCE)
set(NO_EXAMPLES ON CACHE BOOL "" FORCE)
set(NO_TESTS ON CACHE BOOL "" FORCE)
FetchContent_Declare(
	libdatachannel
	GIT_REPOSITORY https://github.com/paullouisageneau/libdatachannel.git
	# v0.25.0
	GIT_TAG af4d275e6a61ba3da7ed83dec8d2edb63f51a2bc
	GIT_SUBMODULES_RECURSE TRUE
)
FetchContent_MakeAvailable(libdatachannel)

add_executable(bench-libdatachannel main.c)
target_link_libraries(bench-libdatachannel PRIVATE LibDataChannel::LibDataChannelStatic m)
