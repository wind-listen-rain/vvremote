# 几个打包脚本共用的函数（sh，用 `. scripts/common.sh` 引入，不单独运行）。

# 要生成的文件已经存在时，先把它改名留作备份，不直接覆盖：dist/ 里同版本号的包可能就是已经发布出去的那个
# （2026-12-15 忘了改版本号，就这样盖掉过一次）。
keep_old() { # <文件>
    [ -e "$1" ] || return 0
    keep_to="$1.bak"
    if [ -e "$keep_to" ]; then
        keep_to="$1.$(date +%Y%m%d-%H%M%S).bak"
    fi
    mv "$1" "$keep_to"
    echo "注意：已经有一个同名的 $(basename "$1")，改名为 $(basename "$keep_to") 留作备份。" >&2
    echo "      如果它是已经发布过的版本，请先确认 Cargo.toml 里的版本号改了没有。" >&2
}
