; vv远程 Windows 安装程序（NSIS 3，Modern UI 2，简体中文）
;
; 本文件必须保存为“UTF-8 带 BOM”，makensis 才会按 UTF-8 读（否则中文变乱码）。
; 不要直接调用 makensis，用 scripts/package-windows.sh（它先生成 dist/vvremote-windows-x64/，
; 再调用 scripts/package-windows-installer.sh 传入下面这些定义）：
;   VERSION      版本号，如 0.1.0（取自根 Cargo.toml）
;   VERSION4     四段版本号，如 0.1.0.0（安装程序自己的版本资源要求四段）
;   SRC_DIR      要安装的整棵目录树（dist/vvremote-windows-x64）
;   NOTICE_FILE  许可页显示的文本（NOTICE-zh.txt 转成 UTF-8 带 BOM、CRLF 换行，文件名只用英文）
;   ICON_FILE    安装/卸载程序的图标（crates/vv-desktop/assets/icon/vvremote.ico）
;   STOP_PS1     结束本程序进程的 PowerShell 脚本（packaging/windows/stop-vvremote.ps1）
;   FILES_NSH    打包脚本按 SRC_DIR 顶层内容生成的宏 VV_REMOVE_PROGRAM_FILES（逐项删除我们装的文件）
;   OUT_FILE     输出的安装程序路径
;
; 要点（详见各段注释）：
; - 只给当前用户安装，不需要管理员权限，全程不弹 UAC。默认装到
;   %LOCALAPPDATA%\Programs\vvremote（和 VS Code 用户版等软件的做法相同）。
;   原因：Sunshine 必须能在它自己所在的文件夹里建 config 目录并写文件（docs/bundling-notes.md），
;   Program Files 普通用户写不进去。
; - 安装路径不限制字符：用户名是中文的电脑上，默认路径本身就含中文。
;   注意：Sunshine 在含中文的路径下是否正常尚未在真机验证。
; - 程序的数据（设置、身份、日志）在 %USERPROFILE%\.vv，不在安装目录。
; - 覆盖安装和卸载前，只按“可执行文件的完整路径在我们的安装目录里”来找要结束的进程，
;   绝不按进程名，所以不会误杀用户自己另装的 Sunshine / Moonlight（见 stop-vvremote.ps1）。
; - 不加防火墙规则，不装服务，不装驱动。
;
; 本脚本只在 Mac 上用 makensis 编译通过，没有在真 Windows 上运行过。

Unicode true
ManifestDPIAware true
RequestExecutionLevel user
SetCompressor /SOLID /FINAL lzma
SetCompressorDictSize 64

!ifdef VERSION & VERSION4 & SRC_DIR & NOTICE_FILE & ICON_FILE & STOP_PS1 & FILES_NSH & OUT_FILE
!else
  !error "缺少定义；请用 scripts/package-windows.sh 生成安装程序"
!endif

!define PRODUCT "vv远程"
!define PUBLISHER "vv远程 开源项目"
!define EXE "vvremote.exe"
; “应用和功能”里的登记位置（当前用户）。
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\vvremote"
; vvremote.exe 自己写的开机自启项（HKCU\...\Run 下的值名）。
!define RUN_SUBKEY "Software\Microsoft\Windows\CurrentVersion\Run"
!define RUN_VALUE "vvremote"
; 开始菜单里的文件夹名。
!define SM_FOLDER "vv远程"

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"
!include "WinVer.nsh"
!include "FileFunc.nsh"
!include "WordFunc.nsh"
!include "${FILES_NSH}"

Name "${PRODUCT}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\vvremote"
; 不用 InstallDirRegKey：上次的位置在 .onInit 里读（要同时判断那里是否真有我们的程序）。
BrandingText "${PRODUCT} ${VERSION}"
ShowInstDetails show
ShowUninstDetails show

; 安装程序自己的版本信息（资源管理器“属性→详细信息”里显示）。
VIProductVersion "${VERSION4}"
VIFileVersion "${VERSION4}"

; ------------------------------------------------------------------ 界面

!define MUI_ICON "${ICON_FILE}"
!define MUI_UNICON "${ICON_FILE}"
!define MUI_ABORTWARNING
!define MUI_UNABORTWARNING

; 欢迎
!define MUI_WELCOMEPAGE_TITLE "欢迎安装 ${PRODUCT} ${VERSION}"
!define MUI_WELCOMEPAGE_TEXT "vv远程 是一款开源的远程控制软件：用一台电脑控制另一台电脑。$\r$\n$\r$\n这个向导会把 vv远程 安装到你自己的用户文件夹里（不需要管理员权限），并在开始菜单和桌面上放好图标。$\r$\n$\r$\n如果 vv远程 正在运行，安装时会先把它关掉。$\r$\n$\r$\n点「下一步」继续。"
!insertmacro MUI_PAGE_WELCOME

; 来源与许可证说明。GPL 不要求用户“同意”什么，所以这里只是“下一步”，没有“我接受”。
!define MUI_PAGE_HEADER_TEXT "来源与许可证说明"
!define MUI_PAGE_HEADER_SUBTEXT "vv远程 和它自带的 Sunshine、Moonlight 都是开源软件。"
!define MUI_LICENSEPAGE_TEXT_TOP "下面说明了本软件各部分的来源、许可证和源码获取方式。"
!define MUI_LICENSEPAGE_TEXT_BOTTOM "以上内容也会装到安装文件夹的 licenses 文件夹里。使用 vv远程 不需要你同意任何条款，点「下一步」继续。"
!define MUI_LICENSEPAGE_BUTTON "下一步(&N) >"
!insertmacro MUI_PAGE_LICENSE "${NOTICE_FILE}"

; 安装位置。覆盖安装时跳过这一页，沿用上次的位置（见 DirPre）。
!define MUI_DIRECTORYPAGE_TEXT_TOP "vv远程 将安装到下面的文件夹。一般用默认的位置即可。$\r$\n$\r$\n请不要选「Program Files」这类需要管理员权限的位置。"
!define MUI_PAGE_CUSTOMFUNCTION_PRE DirPre
!define MUI_PAGE_CUSTOMFUNCTION_LEAVE DirLeave
!insertmacro MUI_PAGE_DIRECTORY

!insertmacro MUI_PAGE_INSTFILES

; 完成。安装程序本来就是普通权限，直接启动即可（工作目录是安装目录）。
!define MUI_FINISHPAGE_TITLE "vv远程 已经装好"
!define MUI_FINISHPAGE_TEXT "以后可以从开始菜单或桌面上的「vv远程」图标打开它。$\r$\n$\r$\n第一次使用前，请先看看安装文件夹里的《使用说明.txt》。"
!define MUI_FINISHPAGE_RUN "$INSTDIR\${EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "运行 vv远程"
!insertmacro MUI_PAGE_FINISH

; 卸载
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"

VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "ProductName" "${PRODUCT}"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "FileDescription" "${PRODUCT} 安装程序"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "LegalCopyright" "GPL-3.0-only"

; ------------------------------------------------------------------ 变量

; 1 = 已经装过（覆盖安装/升级），此时沿用上次的安装位置。
Var Upgrade

; ------------------------------------------------------------------ 安装目录检查

; $INSTDIR 是不是“别人的文件夹”：存在、不是空的、里面又没有我们的 vvremote.exe。结果在 $0（1 = 是）。
; 磁盘根目录（如 D:\）一律算“别人的”，即使里面有 vvremote.exe（例如压缩包被解压到了根目录），
; 否则卸载时会把整个盘递归删掉。
Function IsForeignDir
  Push $1
  Push $2
  StrCpy $0 0
  StrLen $1 $INSTDIR
  ${If} $1 <= 3
    StrCpy $0 1
  ${ElseIfNot} ${FileExists} "$INSTDIR\${EXE}"
    ClearErrors
    FindFirst $1 $2 "$INSTDIR\*.*"
    ${DoUntil} ${Errors}
      ${If} $2 != "."
      ${AndIf} $2 != ".."
        StrCpy $0 1
        ${Break}
      ${EndIf}
      FindNext $1 $2
    ${Loop}
    FindClose $1
  ${EndIf}
  Pop $2
  Pop $1
FunctionEnd

; 整理并检查 $INSTDIR。结果在 $0：空字符串表示可以用，否则是给用户看的原因。
;   1. 选中的文件夹里已经有别的东西（又不是我们以前装的）时，自动在后面加一层 \vvremote，
;      这样卸载时整个删掉的只会是我们自己的文件夹（卸载前还会再确认里面有 vvremote.exe）。
;   2. 试着在里面建文件夹、写一个测试文件；写不进去（例如选了 Program Files）就请用户换一个。
;      测试时为此新建的空文件夹会删掉。
; 不检查路径里有没有中文（用户名是中文时默认路径就含中文）。
Function PrepareInstDir
  Push $1
  Push $2
  Push $3

  ; 最多加三层，防止“vvremote 里又有别的东西”时无限套下去。
  StrCpy $3 0
  ${Do}
    Call IsForeignDir
    ${If} $0 = 0
    ${OrIf} $3 >= 3
      ${Break}
    ${EndIf}
    ; 根目录 D:\ 本身带着反斜杠，去掉再接，免得变成 D:\\vvremote。
    StrCpy $1 $INSTDIR 1 -1
    ${If} $1 == "\"
      StrCpy $INSTDIR $INSTDIR -1
    ${EndIf}
    StrCpy $INSTDIR "$INSTDIR\vvremote"
    IntOp $3 $3 + 1
  ${Loop}

  StrCpy $1 0
  ${If} $0 = 1
    StrCpy $0 "这个文件夹里已经有别的文件：$\r$\n$INSTDIR$\r$\n$\r$\n请换一个新的或空的文件夹，一般用默认的位置即可。"
  ${Else}
    StrCpy $0 ""
  ${EndIf}
  ${If} $0 == ""
  ${AndIfNot} ${FileExists} "$INSTDIR\*.*"
    ClearErrors
    CreateDirectory "$INSTDIR"
    ${If} ${Errors}
    ${OrIfNot} ${FileExists} "$INSTDIR\*.*"
      StrCpy $0 "无法在这个位置创建文件夹：$\r$\n$INSTDIR$\r$\n$\r$\n请换一个位置，一般用默认的位置即可。"
    ${Else}
      StrCpy $1 1
    ${EndIf}
  ${EndIf}
  ${If} $0 == ""
    ClearErrors
    FileOpen $2 "$INSTDIR\.vv-write-test" w
    ${If} ${Errors}
      StrCpy $0 "没有权限写入这个文件夹：$\r$\n$INSTDIR$\r$\n$\r$\n请不要选「Program Files」这类需要管理员权限的位置，一般用默认的位置即可。"
    ${Else}
      FileClose $2
      Delete "$INSTDIR\.vv-write-test"
    ${EndIf}
  ${EndIf}
  ${If} $1 = 1
    RMDir "$INSTDIR"
  ${EndIf}

  Pop $3
  Pop $2
  Pop $1
FunctionEnd

; ------------------------------------------------------------------ 结束我们自己的进程（安装和卸载共用）

; 方案（详见 stop-vvremote.ps1 开头）：
;   - 用 64 位 PowerShell 运行随安装程序带着的脚本。安装程序本身是 32 位的，32 位进程读不到
;     64 位进程的完整路径，所以通过 $WINDIR\sysnative 调起 64 位的 powershell.exe。
;   - 安装目录通过环境变量 VV_INSTDIR 传给脚本（避免命令行引号问题），安装程序自己的进程号
;     通过 VV_SELF_PID 传过去，脚本不会结束它。
;   - 脚本只认“可执行文件完整路径在安装目录下”的进程：vvremote.exe、我们目录里的 sunshine.exe、
;     Moonlight.exe，以及 tools 里的命令行工具。用户自己另装的 Sunshine / Moonlight 路径不同，不会被碰到。
;   - 先 detect：有进程在运行时告诉用户、征得同意（静默模式直接继续）；再 stop：
;     先像点窗口的“关闭”一样请它们退出，等 8 秒，剩下的（例如没有窗口的 Sunshine）再强制结束。
;   - 安装程序是普通权限，只能看到、结束当前用户自己的进程；这是按用户安装，安装目录在当前用户
;     自己的文件夹里，别的用户本来也运行不了这里的程序。
;   - PowerShell 不能运行（例如被组策略禁用）时，请用户自己确认程序已退出；万一文件仍被占用，
;     NSIS 写文件失败时会弹出“重试/忽略/中止”，用户还有机会手动关掉程序后重试。
!macro VV_CLOSE_PROCESSES_FUNC UN
Function ${UN}CloseOurProcesses
  Push $0
  Push $1
  ${IfNot} ${FileExists} "$INSTDIR\*.*"
    Goto done
  ${EndIf}

  InitPluginsDir
  File "/oname=$PLUGINSDIR\stop-vvremote.ps1" "${STOP_PS1}"
  System::Call 'kernel32::SetEnvironmentVariable(t "VV_INSTDIR", t "$INSTDIR")'
  System::Call 'kernel32::GetCurrentProcessId()i.r1'
  System::Call 'kernel32::SetEnvironmentVariable(t "VV_SELF_PID", t "$1")'
  StrCpy $1 '"$WINDIR\sysnative\WindowsPowerShell\v1.0\powershell.exe" -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$PLUGINSDIR\stop-vvremote.ps1"'

  DetailPrint "检查 vv远程 是否正在运行…"
  nsExec::ExecToLog '$1 -Mode detect'
  Pop $0
  ${If} $0 == 0
    Goto done
  ${ElseIf} $0 != 10
    ; 检查不了（PowerShell 不能运行）。
    DetailPrint "无法自动检查（返回 $0）"
    MessageBox MB_OKCANCEL|MB_ICONEXCLAMATION "无法自动检查 vv远程 是否正在运行。$\r$\n$\r$\n请确认 vv远程 已经完全退出（包括远程画面窗口），然后点「确定」继续；点「取消」退出。" /SD IDOK IDOK done
    Abort "已取消。"
  ${EndIf}

  MessageBox MB_OKCANCEL|MB_ICONINFORMATION "vv远程 正在运行，需要先把它关掉才能继续。$\r$\n$\r$\n正在进行的远程控制会断开。点「确定」自动关闭并继续，点「取消」退出。" /SD IDOK IDOK stop
  Abort "已取消。"

stop:
  DetailPrint "正在关闭 vv远程…"
  nsExec::ExecToLog '$1 -Mode stop'
  Pop $0
  ${If} $0 == 0
    Goto done
  ${EndIf}
  DetailPrint "没能全部关闭（返回 $0）"
  MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "没能关闭正在运行的 vv远程。$\r$\n$\r$\n请手动退出 vv远程（必要时在任务管理器里结束 vvremote.exe、sunshine.exe、Moonlight.exe），然后点「重试」。" /SD IDCANCEL IDRETRY stop
  Abort "vv远程 仍在运行，已停止。"

done:
  Pop $1
  Pop $0
FunctionEnd
!macroend
!insertmacro VV_CLOSE_PROCESSES_FUNC ""
!insertmacro VV_CLOSE_PROCESSES_FUNC "un."

; ------------------------------------------------------------------ 安装

Function .onInit
  ; 同时只能运行一个安装/卸载程序。
  System::Call 'kernel32::CreateMutex(p 0, i 0, t "vvremote-setup-mutex")p .r1 ?e'
  Pop $0
  ${If} $0 = 183 ; ERROR_ALREADY_EXISTS
    MessageBox MB_OK|MB_ICONEXCLAMATION "vv远程 的安装程序已经在运行了。" /SD IDOK
    SetErrorLevel 1
    Abort
  ${EndIf}

  ${IfNot} ${RunningX64}
  ${OrIfNot} ${AtLeastWin10}
    MessageBox MB_OK|MB_ICONSTOP "vv远程 只支持 64 位的 Windows 10 或更新的版本，这台电脑不能安装。" /SD IDOK
    SetErrorLevel 1
    Abort
  ${EndIf}

  SetRegView 64
  SetShellVarContext current

  ; 装过的话沿用上次的位置（除非用 /D= 指定了别的位置）。
  StrCpy $Upgrade 0
  ReadRegStr $0 HKCU "${UNINST_KEY}" "InstallLocation"
  ${If} $0 != ""
  ${AndIf} ${FileExists} "$0\${EXE}"
    ${If} $INSTDIR == "$LOCALAPPDATA\Programs\vvremote"
      StrCpy $INSTDIR $0
    ${EndIf}
    ${If} $INSTDIR == $0
      StrCpy $Upgrade 1
    ${EndIf}
  ${EndIf}

  ; 静默安装没有“安装位置”这一页，在这里检查 /D= 给的位置。
  ${If} ${Silent}
    Call PrepareInstDir
    ${If} $0 != ""
      SetErrorLevel 2
      Abort
    ${EndIf}
  ${EndIf}
FunctionEnd

Function DirPre
  ; 覆盖安装：不让改位置（要换位置请先卸载），免得留下一份没人管的旧文件。
  ${If} $Upgrade = 1
    Abort
  ${EndIf}
FunctionEnd

Function DirLeave
  Push $1
  StrCpy $1 $INSTDIR
  Call PrepareInstDir
  ${If} $0 != ""
    MessageBox MB_OK|MB_ICONEXCLAMATION "$0"
    Goto stay
  ${EndIf}
  ${If} $INSTDIR != $1
    MessageBox MB_OKCANCEL|MB_ICONINFORMATION "你选的文件夹里已经有别的文件，vv远程 将安装到其中新建的子文件夹：$\r$\n$\r$\n$INSTDIR" IDOK ok
    Goto stay
  ${EndIf}
ok:
  Pop $1
  Return
stay:
  ; 留在这一页，位置恢复成用户原来选的。
  StrCpy $INSTDIR $1
  Pop $1
  Abort
FunctionEnd

Section "vv远程" SecMain
  SectionIn RO
  SetRegView 64
  SetShellVarContext current

  ; 交互安装时 DirLeave 已经整理、检查过；覆盖安装（跳过了位置页）和静默安装在这里或 .onInit 里检查。
  Call PrepareInstDir
  ${If} $0 != ""
    Abort "$0"
  ${EndIf}

  ; 覆盖安装：先关掉正在运行的程序，再删掉上一版的程序文件（数据不在这里，不受影响）。
  Call CloseOurProcesses
  ${If} ${FileExists} "$INSTDIR\${EXE}"
    DetailPrint "删除旧版本的程序文件…"
    !insertmacro VV_REMOVE_PROGRAM_FILES
  ${EndIf}

  SetOutPath "$INSTDIR"
  File /r "${SRC_DIR}\*"
  ; sunshine\config 由 Sunshine / vvremote 运行时自己建（安装目录对当前用户可写），这里不用处理。

  WriteUninstaller "$INSTDIR\uninstall.exe"

  ; 开始菜单和桌面快捷方式（当前用户）。工作目录是安装目录（SetOutPath 的位置）。
  CreateDirectory "$SMPROGRAMS\${SM_FOLDER}"
  CreateShortcut "$SMPROGRAMS\${SM_FOLDER}\vv远程.lnk" "$INSTDIR\${EXE}" "" "$INSTDIR\${EXE}" 0
  CreateShortcut "$SMPROGRAMS\${SM_FOLDER}\卸载 vv远程.lnk" "$INSTDIR\uninstall.exe" "" "$INSTDIR\uninstall.exe" 0
  CreateShortcut "$DESKTOP\vv远程.lnk" "$INSTDIR\${EXE}" "" "$INSTDIR\${EXE}" 0

  ; “应用和功能”里的登记（HKCU，只对当前用户）。
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayName" "${PRODUCT}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\${EXE},0"
  WriteRegStr HKCU "${UNINST_KEY}" "Publisher" "${PUBLISHER}"
  WriteRegStr HKCU "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINST_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${UNINST_KEY}" "EstimatedSize" "$0"
SectionEnd

; ------------------------------------------------------------------ 卸载

Function un.onInit
  System::Call 'kernel32::CreateMutex(p 0, i 0, t "vvremote-setup-mutex")p .r1 ?e'
  Pop $0
  ${If} $0 = 183
    MessageBox MB_OK|MB_ICONEXCLAMATION "vv远程 的安装或卸载程序已经在运行了。" /SD IDOK
    SetErrorLevel 1
    Abort
  ${EndIf}
  SetRegView 64
  SetShellVarContext current
FunctionEnd

Section "Uninstall"
  SetRegView 64
  SetShellVarContext current

  Call un.CloseOurProcesses

  ; 程序文件。确认安装目录里确实有我们的 vvremote.exe 才整个递归删除（连同运行时产生的
  ; sunshine\config 等）；没有的话（例如用户手动删过），只逐项删我们装的那些，再删空文件夹，
  ; 以免把一个不属于我们的文件夹整个删掉。
  ; 另外绝不递归删除磁盘根目录（安装时已经不允许装到根目录，这里再兜一次底）。
  StrLen $0 $INSTDIR
  ${If} ${FileExists} "$INSTDIR\${EXE}"
  ${AndIf} $0 > 3
    RMDir /r "$INSTDIR"
  ${Else}
    !insertmacro VV_REMOVE_PROGRAM_FILES
    Delete "$INSTDIR\selftest-report.txt"
    Delete "$INSTDIR\uninstall.exe"
    RMDir "$INSTDIR"
  ${EndIf}

  Delete "$SMPROGRAMS\${SM_FOLDER}\vv远程.lnk"
  Delete "$SMPROGRAMS\${SM_FOLDER}\卸载 vv远程.lnk"
  RMDir "$SMPROGRAMS\${SM_FOLDER}"
  Delete "$DESKTOP\vv远程.lnk"

  DeleteRegKey HKCU "${UNINST_KEY}"

  ; 开机自启项：只删指向本安装目录的（压缩包版写的同名值不碰）。删不到就算了，不报错。
  ClearErrors
  ReadRegStr $0 HKCU "${RUN_SUBKEY}" "${RUN_VALUE}"
  ${If} $0 != ""
    ClearErrors
    ${WordFind} "$0" "$INSTDIR\${EXE}" "E+1{" $1
    ${IfNot} ${Errors}
      DeleteRegValue HKCU "${RUN_SUBKEY}" "${RUN_VALUE}"
      DetailPrint "已删除开机自启项"
    ${EndIf}
  ${EndIf}
  ClearErrors

  ; 用户数据（本机身份、已信任的设备、设置、日志）默认保留，问过才删；静默卸载一律保留。
  ${If} ${FileExists} "$PROFILE\.vv\*.*"
    MessageBox MB_YESNO|MB_ICONQUESTION|MB_DEFBUTTON2 "是否同时删除 vv远程 保存在这台电脑上的数据？$\r$\n$\r$\n$PROFILE\.vv$\r$\n$\r$\n里面有本机的身份、已信任的设备、设置和日志。删除后无法恢复，以后重新安装时这台电脑会变成一台「新设备」，需要重新配对。$\r$\n$\r$\n只是想重装或升级的话，请选「否」。" /SD IDNO IDNO keep_data
    RMDir /r "$PROFILE\.vv"
    DetailPrint "已删除 $PROFILE\.vv"
  keep_data:
  ${EndIf}
SectionEnd
