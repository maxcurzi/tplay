tplay @VERSION@ for Windows - plays videos, music, pictures and YouTube in the terminal

HOW TO RUN IT
1. Unpack the whole zip somewhere, for example C:\tplay. Keep the files together.
2. Open Windows Terminal in that folder: right-click an empty spot in it and
   choose "Open in Terminal".
3. Type:   .\tplay.exe C:\path\to\video.mp4

Windows may say it doesn't know the publisher, because the program isn't signed.
Choose "More info", then "Run anyway".

YOUTUBE
Download yt-dlp.exe and put it in this folder, next to tplay.exe:
   https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe
It needs deno.exe. Unpack this zip into the same folder:
   https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip
Then:   .\tplay.exe https://www.youtube.com/watch?v=aqz-KE-bpKQ
If YouTube stops working one day, download a newer yt-dlp.exe.

KEYS
   5            sharpest picture (0-9 change the picture mode)
   space        pause
   left, right  skip 5 seconds         j, l     skip 10 seconds
   up, down     volume                 m        mute
   [ and ]      slower, faster         \        normal speed
   g            shades of gray         Shift+C  subtitles
   q            quit
The smaller the text in your terminal (Ctrl and -), the finer the picture.
To start with the sharpest picture:   .\tplay.exe --mode 5 video.mp4
All options:   .\tplay.exe --help

TO REMOVE IT
Delete this folder. It installs nothing and changes no settings.

More: https://github.com/maxcurzi/tplay
Licenses, and where to get the source code: see the "licenses" folder.
