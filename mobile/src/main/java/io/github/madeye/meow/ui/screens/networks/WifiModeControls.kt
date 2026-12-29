package io.github.madeye.meow.ui.screens.networks

import android.os.Build
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.IntrinsicSize
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.TextAutoSize
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.KeyboardArrowRight
import androidx.compose.material.icons.filled.SignalCellularAlt
import androidx.compose.material.icons.filled.Wifi
import androidx.compose.material.icons.filled.WifiOff
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalTextStyle
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import io.github.madeye.meow.R
import io.github.madeye.meow.api.RouteMode
import io.github.madeye.meow.bg.WifiIdentity
import io.github.madeye.meow.preference.WifiModeCommand
import io.github.madeye.meow.preference.WifiModeState
import io.github.madeye.meow.ui.theme.meow

@Composable
internal fun modeName(mode: RouteMode): String = stringResource(
    when (mode) {
        RouteMode.Rule -> R.string.route_mode_rule
        RouteMode.Global -> R.string.route_mode_global
        RouteMode.Direct -> R.string.route_mode_direct
    },
)

@Composable
internal fun ModeSegments(
    mode: RouteMode?,
    enabled: Boolean = true,
    remembered: Boolean = false,
    onSelect: (RouteMode) -> Unit,
) {
    SingleChoiceSegmentedButtonRow(Modifier.fillMaxWidth().height(IntrinsicSize.Min)) {
        RouteMode.entries.forEachIndexed { index, entry ->
            SegmentedButton(
                selected = mode == entry,
                onClick = { if (mode != entry) onSelect(entry) },
                enabled = enabled,
                shape = SegmentedButtonDefaults.itemShape(index, RouteMode.entries.size),
                modifier = Modifier.fillMaxHeight().testTag("route_mode_${entry.wire}"),
                icon = {},
            ) {
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                    if (remembered && mode == entry) {
                        Icon(Icons.Filled.Wifi, null, Modifier.size(13.dp), tint = MaterialTheme.meow.accent)
                    }
                    Text(
                        modeName(entry), maxLines = 1,
                        autoSize = TextAutoSize.StepBased(minFontSize = 10.sp, maxFontSize = LocalTextStyle.current.fontSize),
                    )
                }
            }
        }
    }
}

@Composable
internal fun WifiHomeContext(
    state: WifiModeState,
    onNetworks: () -> Unit,
    onAction: (WifiModeCommand) -> Unit,
    onFix: () -> Unit,
) {
    if (!state.config.enabled || !state.canSelect) return
    val colors = MaterialTheme.meow
    val ssid = state.ssid
    val temporary = state.overrideMode != null
    val unreadable = state.wifi && ssid == null
    val opensNetworks = !temporary && state.matched != null && state.modeApplied
    val mode = modeName(state.mode)
    val title = when {
        !state.modeApplied -> stringResource(R.string.wifi_action_failed)
        temporary -> stringResource(R.string.wifi_for_now, mode)
        unreadable -> wifiUnavailable(state.access)
        opensNetworks -> stringResource(R.string.wifi_remembered_here, ssid.orEmpty(), mode)
        else -> stringResource(R.string.wifi_using_default, ssid ?: stringResource(R.string.wifi_mobile), mode)
    }
    val label = if (state.defaultMode == RouteMode.Direct && (temporary || unreadable || opensNetworks || !state.modeApplied)) {
        stringResource(R.string.wifi_default_direct_context, title)
    } else title
    val open = if (opensNetworks) {
        Modifier.clickable(onClickLabel = stringResource(R.string.wifi_networks), role = Role.Button, onClick = onNetworks)
    } else Modifier
    Row(
        Modifier.fillMaxWidth().heightIn(min = 48.dp).clip(MaterialTheme.shapes.small)
            .then(open).testTag("wifi_home_context"),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(if (temporary) 2.dp else 8.dp),
    ) {
        if (!temporary) Icon(
            imageVector = when {
                unreadable -> Icons.Filled.WifiOff
                state.wifi -> Icons.Filled.Wifi
                else -> Icons.Filled.SignalCellularAlt
            },
            contentDescription = null,
            modifier = Modifier.size(18.dp),
            tint = if (unreadable) colors.warning else colors.accent,
        )
        val emphasized = if (temporary) mode else ssid
        Text(
            buildAnnotatedString {
                append(label)
                val start = emphasized?.let(label::indexOf) ?: -1
                if (start >= 0 && emphasized != null) addStyle(SpanStyle(fontWeight = FontWeight.Bold), start, start + emphasized.length)
            },
            modifier = Modifier.weight(1f).padding(vertical = 4.dp),
            style = MaterialTheme.typography.bodyMedium,
            color = if (temporary) colors.ginger else colors.mutedText,
            maxLines = 1,
            // Keep the mode and any Direct default visible on narrow screens.
            overflow = if (temporary) TextOverflow.MiddleEllipsis else TextOverflow.StartEllipsis,
            autoSize = TextAutoSize.StepBased(minFontSize = 10.sp, maxFontSize = 14.sp),
        )
        if (temporary) {
            val resetLabel = stringResource(R.string.wifi_reset_label)
            TextButton(
                onClick = { onAction(state.select(null)) },
                modifier = Modifier.testTag("wifi_reset").semantics { contentDescription = resetLabel },
                contentPadding = PaddingValues(horizontal = 4.dp),
            ) { Text(stringResource(R.string.wifi_reset)) }
        }
        when {
            !state.modeApplied -> Unit
            opensNetworks -> Icon(Icons.AutoMirrored.Filled.KeyboardArrowRight, null, tint = colors.mutedText)
            ssid != null -> RememberButton(state, onAction)
            temporary -> {
                val defaultLabel = stringResource(R.string.wifi_set_default_label, mode)
                var confirm by remember(state.target) { mutableStateOf(false) }
                TextButton(
                    onClick = {
                        if (state.mode == RouteMode.Direct) confirm = true else onAction(state.setAsDefault())
                    },
                    modifier = Modifier.testTag("wifi_set_default").semantics { contentDescription = defaultLabel },
                    contentPadding = PaddingValues(horizontal = 4.dp),
                ) { Text(stringResource(R.string.wifi_set_default)) }
                if (confirm) DirectDefaultDialog({ confirm = false }) {
                    confirm = false
                    onAction(state.setAsDefault())
                }
            }
            unreadable -> TextButton(onClick = onFix) { Text(stringResource(R.string.wifi_fix)) }
        }
    }
}

@Composable
internal fun DirectDefaultDialog(dismiss: () -> Unit, confirm: () -> Unit) {
    AlertDialog(
        onDismissRequest = dismiss,
        title = { Text(stringResource(R.string.wifi_set_default)) },
        text = { Text(stringResource(R.string.wifi_default_direct_warning)) },
        confirmButton = {
            TextButton(onClick = confirm, modifier = Modifier.testTag("wifi_confirm_default")) {
                Text(stringResource(R.string.wifi_set_default))
            }
        },
        dismissButton = { TextButton(onClick = dismiss) { Text(stringResource(R.string.common_cancel)) } },
    )
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun RememberButton(state: WifiModeState, onRemember: (WifiModeCommand.SetRule) -> Unit) {
    val ssid = state.ssid ?: return
    val rememberLabel = stringResource(R.string.wifi_remember)
    var showSheet by remember(state.target) { mutableStateOf(false) }
    FilledTonalButton(
        onClick = {
            if (state.mode == RouteMode.Direct && Build.VERSION.SDK_INT >= 29) showSheet = true
            else onRemember(state.remember())
        },
        contentPadding = PaddingValues(horizontal = 12.dp, vertical = 4.dp),
        modifier = Modifier.testTag("wifi_remember"),
    ) { Text(rememberLabel) }
    if (!showSheet) return
    var useDns by remember(state.target) { mutableStateOf(state.remembered?.let { it.dns == "wifi" } ?: true) }
    ModalBottomSheet(onDismissRequest = { showSheet = false }, containerColor = MaterialTheme.meow.panel) {
        Column(
            modifier = Modifier.verticalScroll(rememberScrollState()).padding(start = 24.dp, end = 24.dp, bottom = 24.dp)
                .testTag("wifi_remember_sheet"),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(stringResource(R.string.wifi_direct_here, ssid), style = MaterialTheme.typography.headlineSmall)
            val label = stringResource(R.string.wifi_remember_dns)
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                Column(Modifier.weight(1f)) {
                    Text(label, style = MaterialTheme.typography.titleSmall)
                    Text(stringResource(R.string.wifi_dns_notice), style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.meow.mutedText)
                }
                Switch(
                    checked = useDns, onCheckedChange = { useDns = it },
                    modifier = Modifier.testTag("wifi_dns_switch").semantics { contentDescription = label },
                )
            }
            state.privateDnsNote(Build.VERSION.SDK_INT)?.let {
                if (useDns) Text(stringResource(R.string.wifi_dns_private, it), style = MaterialTheme.typography.bodySmall)
            }
            Button(
                onClick = {
                    showSheet = false
                    onRemember(state.remember(if (useDns) "wifi" else "profile"))
                },
                modifier = Modifier.fillMaxWidth().testTag("wifi_confirm_remember"),
            ) { Text(rememberLabel) }
        }
    }
}

@Composable
internal fun wifiUnavailable(access: WifiIdentity.Access): String = stringResource(
    when (access) {
        WifiIdentity.Access.LocationOff -> R.string.wifi_location_off
        WifiIdentity.Access.ForegroundDenied -> R.string.wifi_location_denied
        WifiIdentity.Access.BackgroundMissing -> R.string.wifi_background_missing
        WifiIdentity.Access.Ready -> R.string.wifi_name_unavailable
    },
)
