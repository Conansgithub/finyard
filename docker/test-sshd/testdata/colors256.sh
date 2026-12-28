#!/usr/bin/env bash
# 256 色：16 个基础色 + 6x6x6 色块 + 24 级灰，最后一行是常用 SGR 属性。
for i in $(seq 0 15); do
  printf '\e[48;5;%dm %3d \e[0m' "$i" "$i"
  if (( i == 7 )); then echo; fi
done
echo
for i in $(seq 16 231); do
  printf '\e[48;5;%dm%4d\e[0m' "$i" "$i"
  if (( (i - 15) % 18 == 0 )); then echo; fi
done
for i in $(seq 232 255); do printf '\e[48;5;%dm%4d\e[0m' "$i" "$i"; done
echo
for a in 1 2 3 4 7 9; do printf '\e[%dmSGR %d\e[0m  ' "$a" "$a"; done
echo
