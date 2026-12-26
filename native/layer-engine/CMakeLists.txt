# Builds llama-server and layer-engine from one llama.cpp release, as one backend package needs them.
# scripts/build-llm-engine.sh does this for Linux. By hand, on any platform:
#   cmake -S native/layer-engine -B build -DLLAMA_CPP_DIR=<llama.cpp source> -DCMAKE_BUILD_TYPE=Release
#   cmake --build build --config Release --target layer-engine llama-server
cmake_minimum_required(VERSION 3.18)
project(hivemind-layer-engine C CXX)

set(LLAMA_CPP_DIR "" CACHE PATH "Source of the pinned llama.cpp release")
if(NOT EXISTS "${LLAMA_CPP_DIR}/include/llama.h")
    message(FATAL_ERROR "set LLAMA_CPP_DIR to the llama.cpp source")
endif()
set(CMAKE_CXX_STANDARD 17)
set(LLAMA_BUILD_TESTS OFF CACHE BOOL "" FORCE)
set(LLAMA_BUILD_EXAMPLES OFF CACHE BOOL "" FORCE)
set(LLAMA_BUILD_COMMON ON CACHE BOOL "" FORCE)
set(LLAMA_BUILD_TOOLS ON CACHE BOOL "" FORCE)
set(LLAMA_BUILD_SERVER ON CACHE BOOL "" FORCE)
# The server listens on loopback for the Worker only: no web page to download and no TLS library to depend on.
set(LLAMA_USE_PREBUILT_UI OFF CACHE BOOL "" FORCE)
set(LLAMA_OPENSSL OFF CACHE BOOL "" FORCE)

# One package serves every CPU of a platform: each instruction set is a library of its own, chosen at start.
set(BUILD_SHARED_LIBS ON CACHE BOOL "")
set(GGML_NATIVE OFF CACHE BOOL "")
set(GGML_BACKEND_DL ON CACHE BOOL "")
set(GGML_CPU_ALL_VARIANTS ON CACHE BOOL "")
# libgomp is not part of a base system. ggml has its own thread pool.
set(GGML_OPENMP OFF CACHE BOOL "")

# The package is one flat directory, wherever it is unpacked.
set(CMAKE_RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin")
set(CMAKE_LIBRARY_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin")
set(CMAKE_BUILD_RPATH_USE_ORIGIN ON)
if(NOT WIN32)
    set(CMAKE_BUILD_WITH_INSTALL_RPATH ON)
    if(APPLE)
        set(CMAKE_INSTALL_RPATH "@loader_path")
    else()
        set(CMAKE_INSTALL_RPATH "$ORIGIN")
    endif()
endif()
add_subdirectory("${LLAMA_CPP_DIR}" llama.cpp)

add_executable(layer-engine main.cpp)
# The library was renamed between llama.cpp releases.
if(TARGET llama-common)
    target_link_libraries(layer-engine PRIVATE llama-common llama ggml)
else()
    target_link_libraries(layer-engine PRIVATE common llama ggml)
endif()
target_include_directories(layer-engine PRIVATE "${LLAMA_CPP_DIR}/common" "${LLAMA_CPP_DIR}/vendor")
install(TARGETS layer-engine RUNTIME)
