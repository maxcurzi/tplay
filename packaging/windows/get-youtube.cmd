@echo off
rem Puts the current yt-dlp and Deno next to tplay.exe, which needs them for YouTube.
rem Run it again to update them.
setlocal
set "curl=%SystemRoot%\System32\curl.exe" & set "tar=%SystemRoot%\System32\tar.exe"
pushd "%~dp0" || (pause & exit /b 1)
rem Programs are complete before they replace the ones that are there.
set "new=get-youtube.tmp"
if not exist %new% mkdir %new% || goto failed

echo Downloading yt-dlp...
"%curl%" -fL --retry 3 --progress-bar -o %new%\yt-dlp.exe https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe || goto failed
move /y %new%\yt-dlp.exe yt-dlp.exe >nul || goto failed

echo Downloading Deno, which yt-dlp needs...
"%curl%" -fL --retry 3 --progress-bar -o %new%\deno.zip https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip || goto failed
"%tar%" -xf %new%\deno.zip -C %new% deno.exe || goto failed
move /y %new%\deno.exe deno.exe >nul || goto failed
rmdir /s /q %new%

echo.
echo Done. YouTube links should play now:
echo    .\tplay.exe https://www.youtube.com/watch?v=aqz-KE-bpKQ
pause
exit /b 0

:failed
echo.
echo That didn't work. If tplay is playing something, quit it, then try again.
rmdir /s /q %new% 2>nul
pause
exit /b 1
