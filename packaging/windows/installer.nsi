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
; 两种安装方式（选择页在“安装位置”之前）：
;
; 【标准安装】（默认，和以前完全一样）
; - 只给当前用户安装，不需要管理员权限，全程不弹 UAC。默认装到
;   %LOCALAPPDATA%\Programs\vvremote（和 VS Code 用户版等软件的做法相同）。
;   原因：Sunshine 必须能在它自己所在的文件夹里建 config 目录并写文件（docs/bundling-notes.md），
;   Program Files 普通用户写不进去。
; - 安装路径不限制字符：用户名是中文的电脑上，默认路径本身就含中文。
;   注意：Sunshine 在含中文的路径下是否正常尚未在真机验证。
; - 程序的数据（设置、身份、日志）在 %USERPROFILE%\.vv，不在安装目录。
; - 不加防火墙规则，不装服务，不装驱动。
;
; 【完整安装】（要管理员权限）
; - 装到 $PROGRAMFILES64\vvremote（不让改位置：系统服务以 SYSTEM 身份运行的程序必须放在普通用户改不了的地方），
;   快捷方式和“应用和功能”的登记用所有用户的位置（HKLM）。Sunshine 由 SYSTEM 身份运行，能在 Program Files
;   里建它的 config 文件夹。
; - 文件拷完后运行 vvremote.exe --headless service-install --owner-sid <发起安装的那个账号的 SID>：
;   准备 %ProgramData%\vvremote（权限见 docs/技术说明.md）、写 HKLM\SOFTWARE\vvremote、建立并启动系统服务。
; - 不是管理员时：先在普通权限下用 PowerShell 取到当前账号的 SID，再以管理员身份重新运行安装程序本身
;   （参数 /FULL /ELEVATED /OWNERSID=…），原来的实例隐藏窗口等它结束；成功后由原来的实例（它的 HKCU
;   才是这个账号的）删掉这个账号原来的标准安装。在权限确认框里点“否”时回到选择页。
; - 静默安装：/S /FULL，要求已经是管理员（否则返回 2）；/OWNERSID=… 可选，不写时取当前账号。
; - 覆盖安装：先用已装的 vvremote.exe --headless service-stop 停服务（不行时退回 sc stop），再关界面、换文件、
;   重新运行 service-install（它会更新服务配置并启动）。
; - 卸载：卸载程序要管理员权限（不是时以管理员身份重新运行自己）；先 service-uninstall（可选 --purge），
;   再删文件、快捷方式、登记。默认保留 %ProgramData%\vvremote（设备身份），卸载页上有勾选项。
;
; 共同：
; - 覆盖安装和卸载前，只按“可执行文件的完整路径在我们的安装目录里”来找要结束的进程，
;   绝不按进程名，所以不会误杀用户自己另装的 Sunshine / Moonlight（见 stop-vvremote.ps1）。
;
; 在 Mac 上用 makensis 编译。2026-12-21 在一台真 Windows 11 上走过：完整安装、卸载、重新安装。
; 没有在真机上走过的：取消或失败之后重新启动服务（RestartServiceAfterFailure）。

Unicode true
ManifestDPIAware true
RequestExecutionLevel user
SetCompressor /SOLID /FINAL lzma
SetCompressorDictSize 64

!ifdef VERSION & VERSION4 & SRC_DIR & NOTICE_FILE & ICON_FILE & STOP_PS1 & FILES_NSH & OUT_FILE
!else
  !error "缺少定义；请用 scripts/package-windows.sh 生成安装程序"
!endif

; 下面用 System 插件拼 SHELLEXECUTEINFOW 时按 32 位的结构体布局（共 60 字节）写死，安装程序必须是 32 位的。
!if ${NSIS_PTR_SIZE} != 4
  !error "本脚本只支持 32 位的安装程序（x86-unicode）"
!endif

!define PRODUCT "vv远程"
!define PUBLISHER "vv远程 开源项目"
!define EXE "vvremote.exe"
; “应用和功能”里的登记位置（标准安装在 HKCU，完整安装在 HKLM，键名相同）。
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\vvremote"
; vvremote.exe 自己写的开机自启项（HKCU\...\Run 下的值名）。
!define RUN_SUBKEY "Software\Microsoft\Windows\CurrentVersion\Run"
!define RUN_VALUE "vvremote"
; 开始菜单里的文件夹名。
!define SM_FOLDER "vv远程"
; 完整安装时 vvremote.exe service-install 写的登记（HKLM，64 位视图）和系统服务名。
!define SVC_REG_KEY "SOFTWARE\vvremote"
!define SVC_NAME "vvremote"
; 同时只能运行一个安装/卸载程序。
!define MUTEX_NAME "vvremote-setup-mutex"

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"
!include "WinVer.nsh"
!include "FileFunc.nsh"
!include "WordFunc.nsh"
!include "nsDialogs.nsh"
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

; ------------------------------------------------------------------ 变量

; 1 = 已经装过（标准安装的覆盖安装/升级），此时沿用上次的安装位置。
Var Upgrade
; 1 = 这次是完整安装。
Var FullInstall
; 1 = 这台电脑上已经是完整安装（不能在这里换回标准安装）。
Var ExistingFull
; 1 = 本实例是被原来的实例以管理员身份启动的（跳过欢迎、许可、选择这几页）。
Var ElevatedChild
; 发起安装的那个账号的 SID（完整安装时交给 service-install）。
Var OwnerSid
; 标准安装时的位置（在选择页上来回切换时恢复用）。
Var StdInstDir
; 安装/卸载程序的互斥体句柄。
Var MutexHandle
; 选择页上的两个单选项。
Var TypeRadioStd
Var TypeRadioFull
; 卸载：1 = 卸载的是完整安装；勾选项和它的结果。
Var UninstFull
Var PurgeCheckbox
Var Purge

; ------------------------------------------------------------------ 界面

!define MUI_ICON "${ICON_FILE}"
!define MUI_UNICON "${ICON_FILE}"
!define MUI_ABORTWARNING
!define MUI_UNABORTWARNING

; 欢迎（以管理员身份重新运行的那个实例跳过）
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfElevatedChild
!define MUI_WELCOMEPAGE_TITLE "欢迎安装 ${PRODUCT} ${VERSION}"
!define MUI_WELCOMEPAGE_TEXT "vv远程 是一款开源的远程控制软件：用一台电脑控制另一台电脑。$\r$\n$\r$\n这个向导会把 vv远程 装到这台电脑上，并在开始菜单和桌面上放好图标。后面会请你选择「标准安装」（不需要管理员权限）或「完整安装」。$\r$\n$\r$\n如果 vv远程 正在运行，安装时会先把它关掉。$\r$\n$\r$\n点「下一步」继续。"
!insertmacro MUI_PAGE_WELCOME

; 来源与许可证说明。GPL 不要求用户“同意”什么，所以这里只是“下一步”，没有“我接受”。
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfElevatedChild
!define MUI_PAGE_HEADER_TEXT "来源与许可证说明"
!define MUI_PAGE_HEADER_SUBTEXT "vv远程 和它自带的 Sunshine、Moonlight 都是开源软件。"
!define MUI_LICENSEPAGE_TEXT_TOP "下面说明了本软件各部分的来源、许可证和源码获取方式。"
!define MUI_LICENSEPAGE_TEXT_BOTTOM "以上内容也会装到安装文件夹的 licenses 文件夹里。使用 vv远程 不需要你同意任何条款，点「下一步」继续。"
!define MUI_LICENSEPAGE_BUTTON "下一步(&N) >"
!insertmacro MUI_PAGE_LICENSE "${NOTICE_FILE}"

; 选择安装方式（在“安装位置”之前）。
Page custom TypePageShow TypePageLeave

; 安装位置。覆盖安装和完整安装时跳过这一页（见 DirPre）。
!define MUI_DIRECTORYPAGE_TEXT_TOP "vv远程 将安装到下面的文件夹。一般用默认的位置即可。$\r$\n$\r$\n请不要选「Program Files」这类需要管理员权限的位置。"
!define MUI_PAGE_CUSTOMFUNCTION_PRE DirPre
!define MUI_PAGE_CUSTOMFUNCTION_LEAVE DirLeave
!insertmacro MUI_PAGE_DIRECTORY

!insertmacro MUI_PAGE_INSTFILES

; 完成。“运行 vv远程”总是以发起安装的那个普通账号的身份启动（见 RunApp）。
!define MUI_FINISHPAGE_TITLE "vv远程 已经装好"
!define MUI_FINISHPAGE_TEXT "以后可以从开始菜单或桌面上的「vv远程」图标打开它。$\r$\n$\r$\n第一次使用前，请先看看安装文件夹里的《使用说明.txt》。"
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_TEXT "运行 vv远程"
!define MUI_FINISHPAGE_RUN_FUNCTION RunApp
!insertmacro MUI_PAGE_FINISH

; 卸载
!insertmacro MUI_UNPAGE_CONFIRM
UninstPage custom un.PurgePageShow un.PurgePageLeave
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"

VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "ProductName" "${PRODUCT}"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "FileDescription" "${PRODUCT} 安装程序"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "LegalCopyright" "GPL-3.0-only"

; ------------------------------------------------------------------ 权限、身份、互斥（安装和卸载共用）

; 当前进程是不是已提升的管理员（UAC 打开时，未提升的管理员账号也算“不是”）。结果在 $0（1 = 是）。
!macro VV_IS_ADMIN_FUNC UN
Function ${UN}IsAdmin
  UserInfo::GetAccountType
  Pop $0
  ${If} $0 == "Admin"
    StrCpy $0 1
  ${Else}
    StrCpy $0 0
  ${EndIf}
FunctionEnd
!macroend
!insertmacro VV_IS_ADMIN_FUNC ""
!insertmacro VV_IS_ADMIN_FUNC "un."

; 拿互斥体（同时只能运行一个安装/卸载程序）。$R8 = 1 时最多等 10 秒（以管理员身份重新运行的实例：原来的实例
; 刚放开互斥体，还没退出）。拿不到时提示并退出。
!macro VV_TAKE_MUTEX_FUNC UN
Function ${UN}TakeMutex
  Push $0
  Push $1
  Push $2
  StrCpy $2 0
  retry:
    System::Call 'kernel32::CreateMutex(p 0, i 0, t "${MUTEX_NAME}")p .r1 ?e'
    Pop $0
    ${If} $0 = 183 ; ERROR_ALREADY_EXISTS（此时也返回了一个句柄，要关掉）
      System::Call 'kernel32::CloseHandle(p r1)'
      ${If} $R8 = 1
      ${AndIf} $2 < 40
        IntOp $2 $2 + 1
        Sleep 250
        Goto retry
      ${EndIf}
      MessageBox MB_OK|MB_ICONEXCLAMATION "vv远程 的安装或卸载程序已经在运行了。" /SD IDOK
      SetErrorLevel 1
      Quit
    ${EndIf}
  StrCpy $MutexHandle $1
  Pop $2
  Pop $1
  Pop $0
FunctionEnd
!macroend
!insertmacro VV_TAKE_MUTEX_FUNC ""
!insertmacro VV_TAKE_MUTEX_FUNC "un."

; 去掉 $1 末尾的回车、换行、空格。
Function TrimRight1
  Push $2
  ${Do}
    StrCpy $2 $1 1 -1
    ${If} $2 == "$\r"
    ${OrIf} $2 == "$\n"
    ${OrIf} $2 == " "
      StrCpy $1 $1 -1
    ${Else}
      ${Break}
    ${EndIf}
  ${Loop}
  Pop $2
FunctionEnd

; $1 是不是一个用户账号的 SID：以 S-1-5-21- 或 S-1-12-1- 开头，只有数字和连字符，不太长。结果在 $0（1 = 是）。
; vvremote.exe 还会按完整的规则再查一遍；这里先挡住会破坏命令行的字符。
Function CheckSid1
  Push $2
  Push $3
  Push $4
  StrCpy $0 0
  StrLen $3 $1
  StrCpy $2 $1 9
  ${If} $3 > 12
  ${AndIf} $3 < 200
    ${If} $2 == "S-1-5-21-"
    ${OrIf} $2 == "S-1-12-1-"
      StrCpy $0 1
      ; 第 2 个字符起只允许数字和连字符（NSIS 的字符串比较不分大小写，所以开头的 S 单独查过了）。
      StrCpy $4 1
      ${Do}
        ${If} $4 >= $3
          ${Break}
        ${EndIf}
        StrCpy $2 $1 1 $4
        ${If} $2 != "-"
        ${AndIf} $2 != "0"
        ${AndIf} $2 != "1"
        ${AndIf} $2 != "2"
        ${AndIf} $2 != "3"
        ${AndIf} $2 != "4"
        ${AndIf} $2 != "5"
        ${AndIf} $2 != "6"
        ${AndIf} $2 != "7"
        ${AndIf} $2 != "8"
        ${AndIf} $2 != "9"
          StrCpy $0 0
          ${Break}
        ${EndIf}
        IntOp $4 $4 + 1
      ${Loop}
    ${EndIf}
  ${EndIf}
  Pop $4
  Pop $3
  Pop $2
FunctionEnd

; 用 PowerShell 取当前账号的 SID，放进 $OwnerSid（取不到或不像用户账号时为空）。
; 写法参照 CloseOurProcesses：经 sysnative 调 64 位的 powershell.exe，不读配置文件。
Function GetCurrentUserSid
  Push $0
  Push $1
  nsExec::ExecToStack '"$WINDIR\sysnative\WindowsPowerShell\v1.0\powershell.exe" -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "[System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value"'
  Pop $0
  Pop $1
  StrCpy $OwnerSid ""
  ${If} $0 == 0
    Call TrimRight1
    Call CheckSid1
    ${If} $0 = 1
      StrCpy $OwnerSid $1
    ${EndIf}
  ${EndIf}
  Pop $1
  Pop $0
FunctionEnd

; ------------------------------------------------------------------ 安装目录检查（标准安装）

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
;   - 标准安装时安装程序是普通权限，只能看到、结束当前用户自己的进程；完整安装时安装程序是管理员，
;     能结束安装目录里任何账号的进程（例如别的账号开着的界面）。
;   - PowerShell 不能运行（例如被组策略禁用）时，请用户自己确认程序已退出；万一文件仍被占用，
;     NSIS 写文件失败时会弹出“重试/忽略/中止”，用户还有机会手动关掉程序后重试。
; 安装时在上面几处“取消”“没能关闭”之后、Abort 之前用（卸载不用，展开成空）：完整安装的覆盖安装已经先把系统服务
; 停了，就这样退出的话，这台电脑从此不能被控制，直到重启；正远程连着来升级的人再也连不回来。
!macro VV_RESTART_SERVICE UN
!if "${UN}" == ""
  Call RestartServiceAfterFailure
!endif
!macroend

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
    !insertmacro VV_RESTART_SERVICE "${UN}"
    Abort "已取消。"
  ${EndIf}

  MessageBox MB_OKCANCEL|MB_ICONINFORMATION "vv远程 正在运行，需要先把它关掉才能继续。$\r$\n$\r$\n正在进行的远程控制会断开。点「确定」自动关闭并继续，点「取消」退出。" /SD IDOK IDOK stop
  !insertmacro VV_RESTART_SERVICE "${UN}"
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
  !insertmacro VV_RESTART_SERVICE "${UN}"
  Abort "vv远程 仍在运行，已停止。"

done:
  Pop $1
  Pop $0
FunctionEnd
!macroend
!insertmacro VV_CLOSE_PROCESSES_FUNC ""
!insertmacro VV_CLOSE_PROCESSES_FUNC "un."

; 不问用户、直接结束 $R5 这个文件夹里的我们的进程（换成完整安装时清理旧的标准安装用）。失败也不中止。
Function StopProcessesInR5
  Push $0
  Push $1
  InitPluginsDir
  File "/oname=$PLUGINSDIR\stop-vvremote.ps1" "${STOP_PS1}"
  System::Call 'kernel32::SetEnvironmentVariable(t "VV_INSTDIR", t "$R5")'
  System::Call 'kernel32::GetCurrentProcessId()i.r1'
  System::Call 'kernel32::SetEnvironmentVariable(t "VV_SELF_PID", t "$1")'
  nsExec::ExecToLog '"$WINDIR\sysnative\WindowsPowerShell\v1.0\powershell.exe" -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$PLUGINSDIR\stop-vvremote.ps1" -Mode stop'
  Pop $0
  ${If} $0 != 0
    DetailPrint "旧的标准安装里的程序没能全部关闭（返回 $0）"
  ${EndIf}
  Pop $1
  Pop $0
FunctionEnd

; ------------------------------------------------------------------ 从标准安装换成完整安装

; 删掉“当前这个 Windows 账号”的标准安装（HKCU 登记的那一份）：结束它的进程，删程序文件、快捷方式、
; HKCU 的登记和指向它的开机自启项。保留 %USERPROFILE%\.vv（界面第一次连上后台服务时会把被控身份
; 导入过去，设备码和已配对的设备不变）。没有标准安装时什么都不做。
Function RemoveStandardInstall
  Push $R5
  Push $0
  Push $1
  SetRegView 64
  ReadRegStr $R5 HKCU "${UNINST_KEY}" "InstallLocation"
  ${If} $R5 == ""
    Goto out
  ${EndIf}
  ; 万一登记的就是完整安装的位置，绝不动它。
  ${If} $R5 == "$PROGRAMFILES64\vvremote"
    Goto out
  ${EndIf}
  DetailPrint "正在移除这个账号原来的标准安装（$R5，数据保留）…"
  ${If} ${FileExists} "$R5\${EXE}"
    Call StopProcessesInR5
    StrLen $0 $R5
    ${If} $0 > 3
      RMDir /r "$R5"
    ${EndIf}
  ${EndIf}
  ; 快捷方式在这个账号自己的开始菜单和桌面上。
  SetShellVarContext current
  Delete "$SMPROGRAMS\${SM_FOLDER}\vv远程.lnk"
  Delete "$SMPROGRAMS\${SM_FOLDER}\卸载 vv远程.lnk"
  RMDir "$SMPROGRAMS\${SM_FOLDER}"
  Delete "$DESKTOP\vv远程.lnk"
  ${If} $FullInstall = 1
    SetShellVarContext all
  ${EndIf}
  DeleteRegKey HKCU "${UNINST_KEY}"
  ; 开机自启项：只删指向旧位置的。
  ClearErrors
  ReadRegStr $0 HKCU "${RUN_SUBKEY}" "${RUN_VALUE}"
  ${If} $0 != ""
    ClearErrors
    ${WordFind} "$0" "$R5\${EXE}" "E+1{" $1
    ${IfNot} ${Errors}
      DeleteRegValue HKCU "${RUN_SUBKEY}" "${RUN_VALUE}"
      DetailPrint "已删除指向旧位置的开机自启项"
    ${EndIf}
  ${EndIf}
  ClearErrors
out:
  Pop $1
  Pop $0
  Pop $R5
FunctionEnd

; 换成完整安装、以管理员身份重新运行之前（在选择页上调用，所以不用 Abort）：这个账号原来的标准安装里
; 有程序在运行时，问过用户后关掉。结果在 $0：1 = 可以继续（没在运行、已关掉、或检查不了），0 = 用户取消。
; 检查不了（PowerShell 不能运行）时照样继续：装好后原来的实例在 RemoveStandardInstall 里还会再关一次。
Function CloseStandardBeforeElevate
  Push $1
  Push $2
  StrCpy $0 1
  ReadRegStr $2 HKCU "${UNINST_KEY}" "InstallLocation"
  ${If} $2 == ""
    Goto done
  ${EndIf}
  ${IfNot} ${FileExists} "$2\${EXE}"
    Goto done
  ${EndIf}
  InitPluginsDir
  File "/oname=$PLUGINSDIR\stop-vvremote.ps1" "${STOP_PS1}"
  System::Call 'kernel32::SetEnvironmentVariable(t "VV_INSTDIR", t "$2")'
  System::Call 'kernel32::GetCurrentProcessId()i.r1'
  System::Call 'kernel32::SetEnvironmentVariable(t "VV_SELF_PID", t "$1")'
  StrCpy $1 '"$WINDIR\sysnative\WindowsPowerShell\v1.0\powershell.exe" -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$PLUGINSDIR\stop-vvremote.ps1"'
  nsExec::Exec '$1 -Mode detect'
  Pop $2
  ${If} $2 != 10
    Goto done
  ${EndIf}
  MessageBox MB_OKCANCEL|MB_ICONINFORMATION "vv远程 正在运行，需要先把它关掉才能换成完整安装。$\r$\n$\r$\n正在进行的远程控制会断开。点「确定」自动关闭并继续，点「取消」留在这一页。" IDOK stop
  StrCpy $0 0
  Goto done
stop:
  nsExec::Exec '$1 -Mode stop'
  Pop $2
  ${If} $2 != 0
    MessageBox MB_OK|MB_ICONEXCLAMATION "没能关闭正在运行的 vv远程（返回 $2）。请手动退出它（包括远程画面窗口），再点「下一步」。"
    StrCpy $0 0
  ${EndIf}
done:
  Pop $2
  Pop $1
FunctionEnd

; ------------------------------------------------------------------ 以管理员身份重新运行

; 以管理员身份重新运行安装程序本身（参数 /FULL /ELEVATED /OWNERSID=…），隐藏本实例的窗口等它结束：
; 成功时（退出码 0）在本实例里删掉这个账号原来的标准安装（本实例的 HKCU 才是这个账号的），然后退出。
; 用户在权限确认框里点“否”或启动失败时，给出提示并留在选择页（调用方 Abort）。返回值在 $0（1 = 已经退出不会回来）。
Function ElevateSelf
  Push $1
  Push $2
  Push $3
  Push $4
  Push $5
  Call GetCurrentUserSid
  ${If} $OwnerSid == ""
    MessageBox MB_OK|MB_ICONEXCLAMATION "取不到当前 Windows 账号的标识，没法做完整安装（可能是 PowerShell 被禁用了）。$\r$\n$\r$\n可以改选「标准安装」。"
    StrCpy $0 0
    Goto out
  ${EndIf}
  ; 这个账号原来的标准安装如果正开着，先（经用户同意）关掉：两者共用 %USERPROFILE%\.vv，旧的不关，
  ; 装好后从完成页打开的新界面会发现“已经有一个在运行”，只把旧窗口调到前面就退出了。
  Call CloseStandardBeforeElevate
  ${If} $0 != 1
    StrCpy $0 0
    Goto out
  ${EndIf}
  ; 放开互斥体，让新的实例能拿到它。
  System::Call 'kernel32::CloseHandle(p $MutexHandle)'
  StrCpy $MutexHandle 0
  StrCpy $2 "/FULL /ELEVATED /OWNERSID=$OwnerSid"
  ; SHELLEXECUTEINFOW（32 位布局）：cbSize=60，fMask=SEE_MASK_NOCLOSEPROCESS(0x40)|SEE_MASK_NOASYNC(0x100)，
  ; hwnd，lpVerb="runas"，lpFile=本安装程序，lpParameters，lpDirectory，nShow=SW_SHOWNORMAL(1)，
  ; hInstApp，lpIDList，lpClass，hkeyClass，dwHotKey，hIcon，hProcess（输出）。
  System::Call '*(i 60, i 0x140, p $HWNDPARENT, w "runas", w "$EXEPATH", w r2, p 0, i 1, p 0, p 0, p 0, p 0, i 0, p 0, p 0)p .r1'
  System::Call 'shell32::ShellExecuteExW(p r1)i .r3 ?e'
  Pop $4
  System::Call '*$1(i, i, p, p, p, p, p, i, p, p, p, p, i, p, p .r5)'
  System::Free $1
  ${If} $3 = 0
    ; 没有启动：重新拿回互斥体，留在选择页。
    Push $R8
    StrCpy $R8 0
    Call TakeMutex
    Pop $R8
    ${If} $4 = 1223 ; ERROR_CANCELLED
      MessageBox MB_OK|MB_ICONINFORMATION "完整安装需要管理员权限，你在权限确认框里选了「否」。$\r$\n$\r$\n可以再试一次，或者改选「标准安装」。"
    ${Else}
      MessageBox MB_OK|MB_ICONEXCLAMATION "没能以管理员身份启动安装程序（错误 $4）。$\r$\n$\r$\n可以再试一次，或者改选「标准安装」。"
    ${EndIf}
    StrCpy $0 0
    Goto out
  ${EndIf}
  ; 已经启动：隐藏本窗口，等它结束。
  HideWindow
  System::Call 'kernel32::WaitForSingleObject(p r5, i -1)'
  StrCpy $3 1
  System::Call 'kernel32::GetExitCodeProcess(p r5, *i .r3)'
  System::Call 'kernel32::CloseHandle(p r5)'
  ${If} $3 = 0
    ; 以管理员身份运行的那个实例装好了：删掉这个账号原来的标准安装（静默，不弹窗）。
    SetDetailsPrint none
    Call RemoveStandardInstall
  ${EndIf}
  SetErrorLevel $3
  Quit
out:
  Pop $5
  Pop $4
  Pop $3
  Pop $2
  Pop $1
FunctionEnd

; ------------------------------------------------------------------ 页面

Function SkipIfElevatedChild
  ${If} $ElevatedChild = 1
    Abort
  ${EndIf}
FunctionEnd

Function TypePageShow
  ${If} $ElevatedChild = 1
    Abort
  ${EndIf}
  !insertmacro MUI_HEADER_TEXT "选择安装方式" "一般选「标准安装」就够用了。"
  nsDialogs::Create 1018
  Pop $0
  ${If} $0 == error
    Abort
  ${EndIf}
  ${NSD_CreateFirstRadioButton} 0 0 100% 12u "标准安装（推荐，不需要管理员权限）"
  Pop $TypeRadioStd
  ${NSD_CreateLabel} 12u 14u -12u 26u "只给当前这个 Windows 账号安装，装在你自己的用户文件夹里。电脑锁屏、弹出权限确认框、停在登录界面时，对方看到的画面会卡住或变黑。"
  Pop $0
  ${NSD_CreateRadioButton} 0 46u 100% 12u "完整安装（需要管理员权限）"
  Pop $TypeRadioFull
  ${NSD_CreateLabel} 12u 60u -12u 56u "电脑锁屏、弹出权限确认框、重启后停在登录界面时也能被控制。会装一个开机自动运行的后台服务。$\r$\n只适合你自己的电脑：这台电脑上以你的账号运行的程序都能操作它（例如打开或关闭“允许控制本机”）。这台电脑上的其他 Windows 账号不能管理它。"
  Pop $0
  ${If} $FullInstall = 1
    ${NSD_Check} $TypeRadioFull
  ${Else}
    ${NSD_Check} $TypeRadioStd
  ${EndIf}
  ${If} $ExistingFull = 1
    EnableWindow $TypeRadioStd 0
    ${NSD_CreateLabel} 0 120u 100% 20u "这台电脑上已经是完整安装，这次会覆盖安装。要换回标准安装，请先卸载 vv远程。"
    Pop $0
  ${EndIf}
  nsDialogs::Show
FunctionEnd

Function TypePageLeave
  ${NSD_GetState} $TypeRadioFull $0
  ${If} $0 = ${BST_CHECKED}
    StrCpy $FullInstall 1
    Call IsAdmin
    ${If} $0 = 1
      ; 本来就是管理员（例如右键“以管理员身份运行”）：就在本实例里装。
      SetShellVarContext all
      StrCpy $INSTDIR "$PROGRAMFILES64\vvremote"
      ${If} $OwnerSid == ""
        Call GetCurrentUserSid
      ${EndIf}
      ${If} $OwnerSid == ""
        MessageBox MB_OK|MB_ICONEXCLAMATION "取不到当前 Windows 账号的标识，没法做完整安装（可能是 PowerShell 被禁用了）。可以改选「标准安装」。"
        Abort
      ${EndIf}
      Return
    ${EndIf}
    Call ElevateSelf
    ; 回到这里说明没有以管理员身份启动成功：留在本页。
    Abort
  ${EndIf}
  ; 标准安装。
  StrCpy $FullInstall 0
  SetShellVarContext current
  StrCpy $INSTDIR $StdInstDir
FunctionEnd

Function DirPre
  ; 覆盖安装：不让改位置（要换位置请先卸载），免得留下一份没人管的旧文件。
  ; 完整安装：位置固定在 Program Files 里。
  ${If} $Upgrade = 1
  ${OrIf} $FullInstall = 1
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
  StrCpy $StdInstDir $INSTDIR
  Pop $1
  Return
stay:
  ; 留在这一页，位置恢复成用户原来选的。
  StrCpy $INSTDIR $1
  Pop $1
  Abort
FunctionEnd

; 完成页上的“运行 vv远程”：总是以发起安装的普通账号的身份启动界面。
; 完整安装时安装程序是管理员身份，直接 Exec 会让界面也以管理员身份运行；让资源管理器代为启动
; （它把请求交给正在运行的桌面，那里是这个账号的普通权限）。标准安装本来就是普通权限，照旧直接启动。
Function RunApp
  ${If} $FullInstall = 1
    Exec '"$WINDIR\explorer.exe" "$INSTDIR\${EXE}"'
  ${Else}
    Exec '"$INSTDIR\${EXE}"'
  ${EndIf}
FunctionEnd

; ------------------------------------------------------------------ 安装

Function .onInit
  ${GetParameters} $R0
  StrCpy $FullInstall 0
  StrCpy $ExistingFull 0
  StrCpy $ElevatedChild 0
  StrCpy $OwnerSid ""
  ClearErrors
  ${GetOptions} $R0 "/FULL" $R1
  ${IfNot} ${Errors}
    StrCpy $FullInstall 1
  ${EndIf}
  ClearErrors
  ${GetOptions} $R0 "/ELEVATED" $R1
  ${IfNot} ${Errors}
    StrCpy $ElevatedChild 1
  ${EndIf}
  ClearErrors
  ${GetOptions} $R0 "/OWNERSID=" $R1
  ${IfNot} ${Errors}
    StrCpy $1 $R1
    Call TrimRight1
    Call CheckSid1
    ${If} $0 = 1
      StrCpy $OwnerSid $1
    ${Else}
      MessageBox MB_OK|MB_ICONSTOP "/OWNERSID= 后面不是一个用户账号的标识。" /SD IDOK
      SetErrorLevel 2
      Quit
    ${EndIf}
  ${EndIf}
  ClearErrors

  ; 同时只能运行一个安装/卸载程序（以管理员身份重新运行的实例稍等原来的实例放开）。
  StrCpy $R8 $ElevatedChild
  Call TakeMutex

  ${IfNot} ${RunningX64}
  ${OrIfNot} ${AtLeastWin10}
    MessageBox MB_OK|MB_ICONSTOP "vv远程 只支持 64 位的 Windows 10 或更新的版本，这台电脑不能安装。" /SD IDOK
    SetErrorLevel 1
    Quit
  ${EndIf}

  SetRegView 64

  ; 这台电脑上已经是完整安装：这次也只能是完整安装（覆盖）。
  ReadRegStr $0 HKLM "${SVC_REG_KEY}" "Mode"
  ReadRegStr $1 HKLM "${UNINST_KEY}" "InstallLocation"
  ${If} $0 == "service"
  ${OrIf} $1 != ""
    ${If} ${FileExists} "$PROGRAMFILES64\vvremote\${EXE}"
      StrCpy $ExistingFull 1
      StrCpy $FullInstall 1
    ${EndIf}
  ${EndIf}

  ; 标准安装的默认位置；装过的话沿用上次的位置（除非用 /D= 指定了别的位置）。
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
  StrCpy $StdInstDir $INSTDIR

  ${If} $FullInstall = 1
    Call IsAdmin
    ${If} $0 = 1
      SetShellVarContext all
      StrCpy $INSTDIR "$PROGRAMFILES64\vvremote"
      ${If} $OwnerSid == ""
        Call GetCurrentUserSid
      ${EndIf}
      ${If} ${Silent}
      ${AndIf} $OwnerSid == ""
        ; 例如以 SYSTEM 身份静默安装时取到的不是用户账号：必须用 /OWNERSID= 指定。
        SetErrorLevel 2
        Quit
      ${EndIf}
    ${ElseIf} ${Silent}
      ; 静默的完整安装要求已经是管理员。
      SetErrorLevel 2
      Quit
    ${ElseIf} $ElevatedChild = 1
      ; 以管理员身份重新运行了却不是管理员（不该发生）。
      MessageBox MB_OK|MB_ICONSTOP "安装程序没有拿到管理员权限，没法做完整安装。"
      SetErrorLevel 2
      Quit
    ${EndIf}
    ; 不是管理员的交互安装：选择页上默认选“完整安装”，离开那一页时再以管理员身份重新运行。
  ${Else}
    SetShellVarContext current
    ; 静默安装没有“安装位置”这一页，在这里检查 /D= 给的位置。
    ${If} ${Silent}
      Call PrepareInstDir
      ${If} $0 != ""
        SetErrorLevel 2
        Quit
      ${EndIf}
    ${EndIf}
  ${EndIf}
FunctionEnd

; 完整安装的覆盖安装：先停系统服务并等它停稳（后台进程和 Sunshine 也随之退出），再换文件。
; 优先用已装的 vvremote.exe --headless service-stop（它会等到真正停下）；不行时退回 sc stop 加轮询。
Function StopServiceForUpgrade
  Push $0
  Push $1
  Push $2
  Push $3
  ReadRegStr $0 HKLM "SYSTEM\CurrentControlSet\Services\${SVC_NAME}" "ImagePath"
  ${If} $0 == ""
    Goto done
  ${EndIf}
  DetailPrint "正在停止 vv远程 后台服务…"
  ${If} ${FileExists} "$INSTDIR\${EXE}"
    nsExec::ExecToLog '"$INSTDIR\${EXE}" --headless service-stop'
    Pop $1
    ${If} $1 == 0
      Goto done
    ${EndIf}
    DetailPrint "用 vvremote.exe 没能停下（返回 $1），改用 sc"
  ${EndIf}
  nsExec::ExecToLog '"$SYSDIR\sc.exe" stop ${SVC_NAME}'
  Pop $1
  StrCpy $3 0
  ${Do}
    nsExec::ExecToStack '"$SYSDIR\sc.exe" query ${SVC_NAME}'
    Pop $1
    Pop $2
    ${If} $1 == 1060 ; 服务不存在
      ${Break}
    ${EndIf}
    ClearErrors
    ${WordFind} "$2" "STOPPED" "E+1{" $1
    ${IfNot} ${Errors}
      ${Break}
    ${EndIf}
    ${If} $3 >= 40
      MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "vv远程 后台服务在 40 秒内没有停下。$\r$\n$\r$\n点「重试」再等一会儿，点「取消」退出安装（不改动已装的文件）。" /SD IDCANCEL IDRETRY again
      Call RestartServiceAfterFailure
      Abort "后台服务没有停下，已停止安装。"
      again:
      StrCpy $3 0
    ${EndIf}
    IntOp $3 $3 + 1
    Sleep 1000
  ${Loop}
  ClearErrors
done:
  Pop $3
  Pop $2
  Pop $1
  Pop $0
FunctionEnd

; 只在安装失败或取消时用：完整安装、而且系统服务还在时，把它重新启动。服务本来就在运行时不起作用；程序文件已经
; 删掉一部分时启动不了，忽略。正常安装走不到这里（服务由后面的 service-install 启动）。
Function RestartServiceAfterFailure
  ${If} $FullInstall != 1
    Return
  ${EndIf}
  Push $0
  Push $1
  ReadRegStr $0 HKLM "SYSTEM\CurrentControlSet\Services\${SVC_NAME}" "ImagePath"
  ${If} $0 != ""
    DetailPrint "安装没有完成，正在重新启动 vv远程 后台服务…"
    StrCpy $0 1
    ${If} ${FileExists} "$INSTDIR\${EXE}"
      nsExec::ExecToLog '"$INSTDIR\${EXE}" --headless service-start'
      Pop $0
    ${EndIf}
    ${If} $0 != 0
      ; 退回 sc。服务可能还在停止的过程中（这时启动会失败），隔两秒再试，最多 5 次。
      StrCpy $1 0
      ${Do}
        nsExec::ExecToLog '"$SYSDIR\sc.exe" start ${SVC_NAME}'
        Pop $0
        ${If} $0 == 0
          ${Break}
        ${EndIf}
        IntOp $1 $1 + 1
        ${If} $1 >= 5
          ${Break}
        ${EndIf}
        Sleep 2000
      ${Loop}
    ${EndIf}
  ${EndIf}
  Pop $1
  Pop $0
FunctionEnd

; 安装失败（例如拷文件时出错、用户中止）后，关掉安装窗口时调用。上面几处已经启动过的话，再来一次也没有影响。
Function .onInstFailed
  Call RestartServiceAfterFailure
FunctionEnd

; 两种方式共用：把文件拷进 $INSTDIR（覆盖安装时先删掉上一版的程序文件，数据不在这里）。
Function CopyProgramFiles
  ${If} ${FileExists} "$INSTDIR\${EXE}"
    DetailPrint "删除旧版本的程序文件…"
    !insertmacro VV_REMOVE_PROGRAM_FILES
  ${EndIf}
  SetOutPath "$INSTDIR"
  File /r "${SRC_DIR}\*"
  WriteUninstaller "$INSTDIR\uninstall.exe"
  ; 开始菜单和桌面快捷方式（标准安装：当前用户；完整安装：所有用户）。工作目录是安装目录（SetOutPath 的位置）。
  CreateDirectory "$SMPROGRAMS\${SM_FOLDER}"
  CreateShortcut "$SMPROGRAMS\${SM_FOLDER}\vv远程.lnk" "$INSTDIR\${EXE}" "" "$INSTDIR\${EXE}" 0
  CreateShortcut "$SMPROGRAMS\${SM_FOLDER}\卸载 vv远程.lnk" "$INSTDIR\uninstall.exe" "" "$INSTDIR\uninstall.exe" 0
  CreateShortcut "$DESKTOP\vv远程.lnk" "$INSTDIR\${EXE}" "" "$INSTDIR\${EXE}" 0
FunctionEnd

; “应用和功能”里的登记。第一个参数是根键（HKCU 或 HKLM），用宏展开（NSIS 的注册表指令不接受变量作根键）。
!macro VV_WRITE_UNINST_REG ROOT
  WriteRegStr ${ROOT} "${UNINST_KEY}" "DisplayName" "${PRODUCT}"
  WriteRegStr ${ROOT} "${UNINST_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr ${ROOT} "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\${EXE},0"
  WriteRegStr ${ROOT} "${UNINST_KEY}" "Publisher" "${PUBLISHER}"
  WriteRegStr ${ROOT} "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr ${ROOT} "${UNINST_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr ${ROOT} "${UNINST_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD ${ROOT} "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD ${ROOT} "${UNINST_KEY}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD ${ROOT} "${UNINST_KEY}" "EstimatedSize" "$0"
!macroend

Section "vv远程" SecMain
  SectionIn RO
  SetRegView 64

  ${If} $FullInstall = 1
    ; ---------------- 完整安装 ----------------
    SetShellVarContext all
    StrCpy $INSTDIR "$PROGRAMFILES64\vvremote"
    Call IsAdmin
    ${If} $0 != 1
      Abort "没有管理员权限，没法做完整安装。"
    ${EndIf}
    ${If} $OwnerSid == ""
      Abort "不知道是哪个账号在安装，没法做完整安装。"
    ${EndIf}
    CreateDirectory "$INSTDIR"
    Call StopServiceForUpgrade
    Call CloseOurProcesses
    Call CopyProgramFiles
    !insertmacro VV_WRITE_UNINST_REG HKLM

    DetailPrint "正在安装 vv远程 后台服务…"
    nsExec::ExecToLog '"$INSTDIR\${EXE}" --headless service-install --owner-sid $OwnerSid'
    Pop $0
    ${If} $0 != 0
      DetailPrint "后台服务没能装上（返回 $0）"
      MessageBox MB_OK|MB_ICONSTOP "程序文件已经装好，但后台服务没能装上（返回 $0），锁屏和登录界面时暂时还不能被控制。$\r$\n$\r$\n具体原因记在 $APPDATA\vvremote\logs\service.log 里（安装窗口「显示细节」里也有，但中文可能显示成乱码）。可以重新运行安装程序再试一次；还不行的话，请把那个文件发给开发者。" /SD IDOK
      SetErrorLevel 3
    ${Else}
      ; 本实例就是这个账号自己（右键以管理员身份运行、或静默安装）时，在这里删掉它原来的标准安装；
      ; 由原来的实例以管理员身份启动的，交给原来的实例去删（它的 HKCU 才一定是发起安装的那个账号的）。
      ${If} $ElevatedChild = 0
        Call RemoveStandardInstall
      ${EndIf}
    ${EndIf}
  ${Else}
    ; ---------------- 标准安装（与以前相同） ----------------
    SetShellVarContext current
    ; 交互安装时 DirLeave 已经整理、检查过；覆盖安装（跳过了位置页）和静默安装在这里或 .onInit 里检查。
    Call PrepareInstDir
    ${If} $0 != ""
      Abort "$0"
    ${EndIf}
    ; 覆盖安装：先关掉正在运行的程序，再换文件。
    Call CloseOurProcesses
    Call CopyProgramFiles
    ; sunshine\config 由 Sunshine / vvremote 运行时自己建（安装目录对当前用户可写），这里不用处理。
    !insertmacro VV_WRITE_UNINST_REG HKCU
  ${EndIf}
SectionEnd

; ------------------------------------------------------------------ 卸载

Function un.onInit
  StrCpy $R8 0
  Call un.TakeMutex
  SetRegView 64
  StrCpy $Purge 0
  ; 卸载的是不是完整安装：HKLM 的登记指向本目录。
  StrCpy $UninstFull 0
  ReadRegStr $0 HKLM "${UNINST_KEY}" "InstallLocation"
  ReadRegStr $1 HKLM "${SVC_REG_KEY}" "InstallDir"
  ${If} $0 == $INSTDIR
  ${OrIf} $1 == $INSTDIR
    StrCpy $UninstFull 1
  ${EndIf}
  ${If} $UninstFull = 1
    SetShellVarContext all
    Call un.IsAdmin
    ${If} $0 != 1
      ${If} ${Silent}
        SetErrorLevel 2
        Quit
      ${EndIf}
      ; 以管理员身份重新运行安装目录里的卸载程序（它在 Program Files 里，普通用户改不了），本实例退出。
      System::Call 'kernel32::CloseHandle(p $MutexHandle)'
      System::Call '*(i 60, i 0x100, p 0, w "runas", w "$INSTDIR\uninstall.exe", w "", p 0, i 1, p 0, p 0, p 0, p 0, i 0, p 0, p 0)p .r1'
      System::Call 'shell32::ShellExecuteExW(p r1)i .r2 ?e'
      Pop $3
      System::Free $1
      ${If} $2 = 0
        ${If} $3 = 1223
          MessageBox MB_OK|MB_ICONINFORMATION "卸载完整安装的 vv远程 需要管理员权限，你在权限确认框里选了「否」，没有卸载。"
        ${Else}
          MessageBox MB_OK|MB_ICONEXCLAMATION "没能以管理员身份启动卸载程序（错误 $3），没有卸载。"
        ${EndIf}
        SetErrorLevel 2
      ${EndIf}
      Quit
    ${EndIf}
  ${Else}
    SetShellVarContext current
  ${EndIf}
FunctionEnd

; 完整安装：问要不要同时删掉设备身份和收到的文件（%ProgramData%\vvremote）。默认不删。
Function un.PurgePageShow
  ${If} $UninstFull != 1
    Abort
  ${EndIf}
  !insertmacro MUI_HEADER_TEXT "后台服务的数据" "设备身份、已配对的设备、收到的文件"
  nsDialogs::Create 1018
  Pop $0
  ${If} $0 == error
    Abort
  ${EndIf}
  ${NSD_CreateLabel} 0 0 100% 40u "后台服务的数据保存在 $APPDATA\vvremote（这台电脑的设备身份、已配对的设备、别人发到这台电脑的文件、日志）。$\r$\n默认保留：以后重新安装时设备码和配对关系不变。"
  Pop $0
  ${NSD_CreateCheckbox} 0 48u 100% 24u "同时删除设备身份和收到的文件（删除后无法恢复，重新安装后这台电脑是一台「新设备」，需要重新配对）"
  Pop $PurgeCheckbox
  nsDialogs::Show
FunctionEnd

Function un.PurgePageLeave
  ${NSD_GetState} $PurgeCheckbox $0
  ${If} $0 = ${BST_CHECKED}
    StrCpy $Purge 1
  ${Else}
    StrCpy $Purge 0
  ${EndIf}
FunctionEnd

Section "Uninstall"
  SetRegView 64

  ${If} $UninstFull = 1
    SetShellVarContext all
    ; 先停止并删除系统服务（后台进程和它的 Sunshine 随之正常退出），再删文件。
    StrCpy $1 ""
    ${If} $Purge = 1
      StrCpy $1 " --purge"
    ${EndIf}
    ${If} ${FileExists} "$INSTDIR\${EXE}"
      svc_retry:
      DetailPrint "正在停止并删除 vv远程 后台服务…"
      nsExec::ExecToLog '"$INSTDIR\${EXE}" --headless service-uninstall$1'
      Pop $0
      ${If} $0 != 0
        MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "没能停止或删除 vv远程 后台服务（返回 $0）。$\r$\n$\r$\n点「重试」再试一次；点「取消」停止卸载（文件都保留，可以以后再卸载）。" /SD IDCANCEL IDRETRY svc_retry
        Abort "后台服务没能删除，已停止卸载。"
      ${EndIf}
    ${Else}
      ; 程序文件已经不在了（例如被手动删过）：用系统自带的 sc 删服务，再删登记。
      nsExec::ExecToLog '"$SYSDIR\sc.exe" stop ${SVC_NAME}'
      Pop $0
      Sleep 3000
      nsExec::ExecToLog '"$SYSDIR\sc.exe" delete ${SVC_NAME}'
      Pop $0
      DeleteRegKey HKLM "${SVC_REG_KEY}"
    ${EndIf}
  ${Else}
    SetShellVarContext current
  ${EndIf}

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

  ; 快捷方式（完整安装在所有用户的位置，标准安装在当前用户的位置；上面已经设好了）。
  Delete "$SMPROGRAMS\${SM_FOLDER}\vv远程.lnk"
  Delete "$SMPROGRAMS\${SM_FOLDER}\卸载 vv远程.lnk"
  RMDir "$SMPROGRAMS\${SM_FOLDER}"
  Delete "$DESKTOP\vv远程.lnk"

  ${If} $UninstFull = 1
    DeleteRegKey HKLM "${UNINST_KEY}"
  ${Else}
    DeleteRegKey HKCU "${UNINST_KEY}"
  ${EndIf}

  ; 开机自启项（界面自己写在当前用户的 HKCU 里）：只删指向本安装目录的（压缩包版写的同名值不碰）。
  ; 删不到就算了，不报错。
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

  ; 界面的数据（设置、日志；标准安装时还有本机身份、已信任的设备）默认保留，问过才删；静默卸载一律保留。
  ${If} ${FileExists} "$PROFILE\.vv\*.*"
    MessageBox MB_YESNO|MB_ICONQUESTION|MB_DEFBUTTON2 "是否同时删除 vv远程 保存在这台电脑上的数据？$\r$\n$\r$\n$PROFILE\.vv$\r$\n$\r$\n里面有本机的身份、已信任的设备、设置和日志。删除后无法恢复，以后重新安装时这台电脑会变成一台「新设备」，需要重新配对。$\r$\n$\r$\n只是想重装或升级的话，请选「否」。" /SD IDNO IDNO keep_data
    RMDir /r "$PROFILE\.vv"
    DetailPrint "已删除 $PROFILE\.vv"
  keep_data:
  ${EndIf}
SectionEnd
