#!/usr/bin/env bash
# 24 位真彩色渐变。终端若只支持 256 色，会看到明显的色阶断层。
cols=$(tput cols 2>/dev/null || echo 80)
for row in 0 1 2; do
  for ((x = 0; x < cols; x++)); do
    v=$(( x * 255 / (cols - 1) ))
    case $row in
      0) r=$v; g=$((255 - v)); b=128 ;;
      1) r=$((255 - v)); g=128; b=$v ;;
      2) r=$v; g=$v; b=$v ;;
    esac
    printf '\e[48;2;%d;%d;%dm \e[0m' "$r" "$g" "$b"
  done
  echo
done
