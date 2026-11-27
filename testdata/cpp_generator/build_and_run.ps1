if (Test-Path build) { Remove-Item -Recurse -Force build }
if (Test-Path vcpkg) { Remove-Item -Recurse -Force vcpkg }
git clone --depth 1 --filter=blob:none --sparse https://github.com/Microsoft/vcpkg.git
git -C vcpkg sparse-checkout set scripts ports versions triplets
./vcpkg/bootstrap-vcpkg.bat -disableMetrics
mkdir build | out-null
cmake -B ./build -S . -DCMAKE_TOOLCHAIN_FILE="./vcpkg/scripts/buildsystems/vcpkg.cmake"
cmake --build ./build --config Debug
./build/Debug/main.exe
