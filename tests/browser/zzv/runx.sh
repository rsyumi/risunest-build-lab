# as run.sh, with a screen and a real mouse
sudo apt-get install -y -qq xdotool xvfb > "$EXEC_OUT/apt.log" 2>&1 || { sudo apt-get update -qq; sudo apt-get install -y -qq xdotool xvfb; }
xvfb-run -a -s "-screen 0 1280x1024x24" bash tests/browser/zzv/run.sh "$@"
