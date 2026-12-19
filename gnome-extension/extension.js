import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import St from 'gi://St';

import {Extension, gettext as _} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';

const BUS_NAME = 'org.bridgeway.Daemon1';
const OBJECT_PATH = '/org/bridgeway/Daemon';
const INTERFACE = 'org.bridgeway.Daemon1';

export default class BridgewayExtension extends Extension {
    enable() {
        this._enabled = true;
        this._sessions = new Map();
        this._pendingSignals = new Map();
        this._pendingInputStatus = new Map();
        this._pendingStarts = new Map();
        this._proxy = null;
        this._proxyPromise = null;
        this._signalId = 0;

        this._indicator = new PanelMenu.Button(0.0, _('Bridgeway'));
        this._indicator.add_child(new St.Icon({
            icon_name: 'network-transmit-receive-symbolic',
            style_class: 'system-status-icon',
        }));

        this._shareMenu = new PopupMenu.PopupSubMenuMenuItem(_('Share a Window…'));
        this._shareMenu.menu.addMenuItem(new PopupMenu.PopupMenuItem(_('Loading devices…')));
        this._screenMenu = new PopupMenu.PopupSubMenuMenuItem(_('Use as a Second Screen…'));
        this._screenMenu.menu.addMenuItem(new PopupMenu.PopupMenuItem(_('Loading devices…')));
        for (const menu of [this._shareMenu.menu, this._screenMenu.menu])
            menu.connect('open-state-changed', (_menu, open) => {
                if (open)
                    this._refreshPeers();
            });
        this._indicator.menu.addMenuItem(this._shareMenu);
        this._indicator.menu.addMenuItem(this._screenMenu);
        this._indicator.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());
        this._activeSection = new PopupMenu.PopupMenuSection();
        this._indicator.menu.addMenuItem(this._activeSection);
        this._rebuildActiveMenu();
        Main.panel.addToStatusArea(this.uuid, this._indicator);

        this._connectProxy().catch(error => {
            this._notify(_('Bridgeway is unavailable'), error.message);
        });
    }

    disable() {
        this._enabled = false;
        for (const [sessionId, session] of this._sessions) {
            this._restoreSource(session);
            this._call('StopSession', new GLib.Variant('(s)', [sessionId])).catch(() => {});
        }
        this._sessions.clear();
        this._pendingSignals.clear();
        this._pendingInputStatus.clear();
        this._pendingStarts.clear();
        this._screenMenu = null;

        if (this._proxy && this._signalId)
            this._proxy.disconnect(this._signalId);
        this._proxy = null;
        this._proxyPromise = null;
        this._indicator?.destroy();
        this._indicator = null;
    }

    async _connectProxy() {
        if (this._proxy)
            return this._proxy;
        if (this._proxyPromise)
            return this._proxyPromise;

        this._proxyPromise = new Promise((resolve, reject) => {
            Gio.DBusProxy.new_for_bus(
                Gio.BusType.SESSION,
                Gio.DBusProxyFlags.NONE,
                null,
                BUS_NAME,
                OBJECT_PATH,
                INTERFACE,
                null,
                (source, result) => {
                    try {
                        this._proxy = Gio.DBusProxy.new_for_bus_finish(result);
                        this._signalId = this._proxy.connect(
                            'g-signal',
                            (_proxy, _sender, name, parameters) => this._onSignal(name, parameters)
                        );
                        resolve(this._proxy);
                    } catch (error) {
                        this._proxyPromise = null;
                        reject(error);
                    }
                }
            );
        });
        return this._proxyPromise;
    }

    async _call(method, parameters = null) {
        const proxy = await this._connectProxy();
        return new Promise((resolve, reject) => {
            proxy.call(method, parameters, Gio.DBusCallFlags.NONE, -1, null, (source, result) => {
                try {
                    resolve(source.call_finish(result));
                } catch (error) {
                    reject(error);
                }
            });
        });
    }

    async _refreshPeers() {
        if (!this._enabled)
            return;
        const menus = [this._shareMenu.menu, this._screenMenu.menu];
        for (const menu of menus)
            menu.removeAll();
        try {
            const reply = await this._call('GetAccountDevices');
            if (!this._enabled)
                return;
            const rows = reply.deep_unpack()[0];
            const peers = rows
                .map(([deviceId, name, online]) => ({deviceId, name, online}))
                .filter(peer => peer.online);
            if (peers.length === 0) {
                for (const menu of menus)
                    menu.addMenuItem(new PopupMenu.PopupMenuItem(_('No trusted PCs online')));
                return;
            }

            for (const peer of peers) {
                const windowItem = new PopupMenu.PopupMenuItem(peer.name || peer.deviceId);
                windowItem.connect('activate', () => this._startCast(peer));
                this._shareMenu.menu.addMenuItem(windowItem);

                const screenItem = new PopupMenu.PopupMenuItem(peer.name || peer.deviceId);
                screenItem.connect('activate', () => this._startScreenCast(peer));
                this._screenMenu.menu.addMenuItem(screenItem);
            }
        } catch (error) {
            if (!this._enabled)
                return;
            for (const menu of menus)
                menu.addMenuItem(new PopupMenu.PopupMenuItem(_('Bridgeway daemon unavailable')));
            this._notify(_('Could not list Bridgeway PCs'), error.message);
        }
    }

    async _startCast(peer) {
        const source = global.display.focus_window;
        if (!source) {
            this._notify(_('No window selected'), _('Focus the window you want to share, then try again.'));
            return;
        }

        const title = source.get_title() || _('Shared window');
        this._pendingStarts.set(
            peer.deviceId,
            (this._pendingStarts.get(peer.deviceId) ?? 0) + 1
        );
        try {
            const reply = await this._call(
                'CastWindow',
                new GLib.Variant('(ss)', [peer.deviceId, title])
            );
            const [sessionId] = reply.deep_unpack();
            if (!this._enabled) {
                this._call('StopSession', new GLib.Variant('(s)', [sessionId])).catch(() => {});
                return;
            }
            const session = {
                kind: 'window',
                source,
                title,
                peerName: peer.name || peer.deviceId,
                minimizedByUs: false,
            };
            this._sessions.set(sessionId, session);
            this._rebuildActiveMenu();

            const earlySignal = this._pendingSignals.get(sessionId);
            if (earlySignal) {
                this._pendingSignals.delete(sessionId);
                this._applySessionState(sessionId, earlySignal.state);
            }
            const earlyInputStatus = this._pendingInputStatus.get(sessionId);
            if (earlyInputStatus) {
                this._pendingInputStatus.delete(sessionId);
                this._showInputStatus(earlyInputStatus.keyboard, earlyInputStatus.pointer, earlyInputStatus.detail);
            }
        } catch (error) {
            this._notify(_('Could not start window cast'), error.message);
        } finally {
            const pending = this._pendingStarts.get(peer.deviceId) ?? 0;
            if (pending <= 1)
                this._pendingStarts.delete(peer.deviceId);
            else
                this._pendingStarts.set(peer.deviceId, pending - 1);
        }
    }

    async _startScreenCast(peer) {
        this._pendingStarts.set(
            peer.deviceId,
            (this._pendingStarts.get(peer.deviceId) ?? 0) + 1
        );
        try {
            const reply = await this._call(
                'CastScreen',
                new GLib.Variant('(sb)', [peer.deviceId, true])
            );
            const [sessionId] = reply.deep_unpack();
            if (!this._enabled) {
                this._call('StopSession', new GLib.Variant('(s)', [sessionId])).catch(() => {});
                return;
            }
            const session = {
                kind: 'screen',
                title: _('Second screen'),
                peerName: peer.name || peer.deviceId,
                minimizedByUs: false,
            };
            this._sessions.set(sessionId, session);
            this._rebuildActiveMenu();

            const earlySignal = this._pendingSignals.get(sessionId);
            if (earlySignal) {
                this._pendingSignals.delete(sessionId);
                this._applySessionState(sessionId, earlySignal.state);
            }
            const earlyInputStatus = this._pendingInputStatus.get(sessionId);
            if (earlyInputStatus) {
                this._pendingInputStatus.delete(sessionId);
                this._showInputStatus(
                    earlyInputStatus.keyboard,
                    earlyInputStatus.pointer,
                    earlyInputStatus.detail
                );
            }
        } catch (error) {
            this._notify(
                _('Could not start second screen'),
                `${error.message}\n${_('For an interactive fallback, use Share a Window…')}`
            );
        } finally {
            const pending = this._pendingStarts.get(peer.deviceId) ?? 0;
            if (pending <= 1)
                this._pendingStarts.delete(peer.deviceId);
            else
                this._pendingStarts.set(peer.deviceId, pending - 1);
        }
    }

    _onSignal(name, parameters) {
        if (!this._enabled)
            return;
        const values = parameters.deep_unpack();
        if (name === 'DeviceStatusChanged') {
            if (this._shareMenu.menu.isOpen || this._screenMenu.menu.isOpen)
                this._refreshPeers();
            return;
        }
        if (name === 'CastInputStatus') {
            const [sessionId, deviceId, keyboard, pointer, detail] = values;
            const status = {keyboard, pointer, detail};
            if (this._sessions.has(sessionId))
                this._showInputStatus(keyboard, pointer, detail);
            else if ((this._pendingStarts.get(deviceId) ?? 0) > 0)
                this._pendingInputStatus.set(sessionId, status);
            return;
        }
        if (name !== 'CastSessionChanged')
            return;

        const [sessionId, deviceId, state] = values;
        if (!this._sessions.has(sessionId)) {
            if ((this._pendingStarts.get(deviceId) ?? 0) > 0)
                this._pendingSignals.set(sessionId, {state});
            return;
        }
        this._applySessionState(sessionId, state);
    }

    _applySessionState(sessionId, state) {
        const session = this._sessions.get(sessionId);
        if (!session)
            return;

        if (state === 'active') {
            if (session.kind === 'window' && !session.source.minimized) {
                session.source.minimize();
                session.minimizedByUs = true;
            }
            if (session.kind === 'screen') {
                this._notify(
                    _('Second screen connected'),
                    _('Open Settings → Displays and position the Bridgeway monitor where you want it.')
                );
            } else {
                this._notify(_('Window shared'), _('The receiver accepted the cast.'));
            }
        } else if (state === 'stopped') {
            this._restoreSource(session);
            this._sessions.delete(sessionId);
            this._rebuildActiveMenu();
        }
    }

    _showInputStatus(keyboard, pointer, detail) {
        const available = keyboard || pointer;
        this._notify(
            available ? _('Remote input available') : _('Remote input unavailable'),
            detail
        );
    }

    _restoreSource(session) {
        if (!session.minimizedByUs)
            return;
        try {
            if (session.source.minimized)
                session.source.unminimize();
        } catch (error) {
            console.debug(`Bridgeway: could not restore source window: ${error.message}`);
        }
        session.minimizedByUs = false;
    }

    _rebuildActiveMenu() {
        this._activeSection.removeAll();
        if (this._sessions.size === 0) {
            this._activeSection.addMenuItem(
                new PopupMenu.PopupMenuItem(_('No active casts'))
            );
            return;
        }

        for (const [sessionId, session] of this._sessions) {
            const label = session.kind === 'screen'
                ? `${_('Stop second screen')} → ${session.peerName}`
                : `${_('Stop sharing')} “${session.title}” → ${session.peerName}`;
            const item = new PopupMenu.PopupMenuItem(label);
            item.connect('activate', () => {
                this._call('StopSession', new GLib.Variant('(s)', [sessionId])).catch(error => {
                    this._restoreSource(session);
                    this._sessions.delete(sessionId);
                    this._rebuildActiveMenu();
                    this._notify(
                        session.kind === 'screen'
                            ? _('Could not stop second screen')
                            : _('Could not stop window cast'),
                        error.message
                    );
                });
            });
            this._activeSection.addMenuItem(item);
        }
    }

    _notify(title, message) {
        Main.notify(title, message);
    }
}