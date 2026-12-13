#!/bin/sh

set -eu

ARCH=$(uname -m)
VERSION=$(pacman -Q waydroid-nvidia-bin | awk '{print $2; exit}') # example command to get version of application here
export ARCH VERSION

SHARUN="https://raw.githubusercontent.com/pkgforge-dev/Anylinux-AppImages/refs/heads/main/useful-tools/quick-sharun.sh"
DEBLOATED_PKGS="https://raw.githubusercontent.com/pkgforge-dev/Anylinux-AppImages/refs/heads/main/useful-tools/get-debloated-pkgs.sh"

export OUTPATH=./dist
export OUTNAME="Waydroid-nvidia-${VERSION}-anylinux-${ARCH}.AppImage"
export ADD_HOOKS="self-updater.hook"
#export UPINFO="gh-releases-zsync|${GITHUB_REPOSITORY%/*}|${GITHUB_REPOSITORY#*/}|latest|*$ARCH.AppImage.zsync"
export ICON=./waydroid.svg
export DESKTOP=/usr/share/applications/Waydroid.desktop
export DEPLOY_PYTHON=1

# Remove leftovers
rm -rf AppDir dist

# ADD LIBRARIES
wget --retry-connrefused --tries=30 "$SHARUN" -O ./quick-sharun
wget --retry-connrefused --tries=30 "$DEBLOATED_PKGS" -O ./get-debloated-pkgs
chmod +x ./quick-sharun ./get-debloated-pkgs

# Debloated pkgs
./get-debloated-pkgs --add-common --prefer-nano

# Deploy dependencies
mkdir -p ./AppDir/bin
cp -r /usr/lib/waydroid/* ./AppDir/bin
cp ./hooks/*.hook ./AppDir/bin

#ln -s waydroid.py ./AppDir/bin/waydroid

./quick-sharun \
    /usr/bin/waydroid                    \
    /usr/lib/waydroid-nvidia             \
	/usr/bin/waydroid-nvidia-setup       \
	/usr/bin/nft                         \
	/usr/lib/libnftables.so*             \
	/usr/bin/dnsmasq                     \
	/usr/bin/pgrep                       \
	/usr/bin/12to11                      \
	/usr/bin/init.lxc                    \
	/usr/bin/lxc-*                       \
	/usr/lib/lxc                         \
	/etc/lxc                             \
	/usr/lib/libgtk-3.so*                \
	/usr/lib/libgbinder.so*              \
	/usr/lib/libglibutil.so*             \
	/usr/share/dbus-1                    \
	/usr/bin/zenity
# only the system bus policy is needed, the dbus activation file points to /usr/bin/waydroid
# and the polkit action is only used by the remote init, which we never use
find ./AppDir/share/dbus-1 -type f ! -name 'id.waydro.Container.conf' -delete

# Turn AppDir into AppImage
# disable FUSE since we run into limitations with actions that require elevated rights
echo 'unset APPIMAGE_EXTRACT_AND_RUN' >> ./AppDir/.env
ADD_PERMA_ENV_VARS='APPIMAGE_EXTRACT_AND_RUN=1' ./quick-sharun --make-appimage
