# Backups and alerts for the single machine. Data Lifecycle Manager snapshots
# the retained data disk daily; the host cannot delete the snapshots. The
# host agent publishes health metrics to CloudWatch (namespace Hot/SelfHost),
# and these alarms notify an SNS topic, independently of Hot's own email.
resource "aws_iam_role" "snapshots" {
  name = "hot-${local.config.name}-snapshots"
  assume_role_policy = jsonencode({ Version = "2012-10-17", Statement = [{
    Effect = "Allow", Principal = { Service = "dlm.amazonaws.com" }, Action = "sts:AssumeRole"
  }] })
}
resource "aws_iam_role_policy_attachment" "snapshots" {
  role       = aws_iam_role.snapshots.name
  policy_arn = "arn:aws:iam::aws:policy/service-role/AWSDataLifecycleManagerServiceRole"
}
resource "aws_dlm_lifecycle_policy" "data" {
  description        = "Hot ${local.config.name} data disk"
  execution_role_arn = aws_iam_role.snapshots.arn
  state              = "ENABLED"
  policy_details {
    resource_types = ["VOLUME"]
    target_tags    = { HotDataVolume = local.config.name }
    schedule {
      name = "daily"
      create_rule {
        interval      = 24
        interval_unit = "HOURS"
        times         = [local.config.backup.time_utc]
      }
      retain_rule {
        interval      = local.config.backup.retention_days
        interval_unit = "DAYS"
      }
      copy_tags = true
    }
  }
}
# Alert email is not secret, so the topic uses no customer-managed key;
# CloudWatch cannot publish to a topic encrypted with the AWS-managed SNS key.
resource "aws_sns_topic" "alerts" {
  name = "hot-${local.config.name}-alerts"
}
resource "aws_sns_topic_subscription" "alerts" {
  for_each  = toset(local.config.monitoring.alert_emails)
  topic_arn = aws_sns_topic.alerts.arn
  protocol  = "email"
  endpoint  = each.value
}
locals {
  # Thresholds and sustained windows; see the runbook in infra/README.md.
  alarms = {
    host-down = {
      metric      = "AgentHeartbeat", statistic = "Sum", comparison = "LessThanThreshold", threshold = 1,
      period      = 300, periods = 1, missing = "breaching",
      description = "The host agent stopped reporting: the VM, Docker, or the agent is down."
    }
    services-unhealthy = {
      metric      = "UnhealthyServices", statistic = "Minimum", comparison = "GreaterThanThreshold", threshold = 0,
      period      = 300, periods = 3, missing = "notBreaching",
      description = "A Hot, ingress, or local data service has not been running and healthy for 15 minutes."
    }
    scheduler-stopped = {
      metric      = "SchedulerRunning", statistic = "Maximum", comparison = "LessThanThreshold", threshold = 1,
      period      = 300, periods = 2, missing = "notBreaching",
      description = "The scheduler has not been running for 10 minutes: schedules are not firing."
    }
    dependencies-unreachable = {
      metric      = "DependenciesReachable", statistic = "Maximum", comparison = "LessThanThreshold", threshold = 1,
      period      = 300, periods = 2, missing = "notBreaching",
      description = "PostgreSQL or Valkey has been unreachable from the host for 10 minutes."
    }
    not-ready = {
      metric      = "Ready", statistic = "Maximum", comparison = "LessThanThreshold", threshold = 1,
      period      = 300, periods = 3, missing = "notBreaching",
      description = "The app or API has not answered through the ingress for 15 minutes."
    }
    disk-pressure = {
      metric      = "DataDiskUsedPercent", statistic = "Maximum", comparison = "GreaterThanThreshold", threshold = 85,
      period      = 300, periods = 3, missing = "notBreaching",
      description = "The data disk is over 85% full (space or inodes)."
    }
    backup-stale = {
      metric      = "BackupAgeHours", statistic = "Minimum", comparison = "GreaterThanThreshold", threshold = 30,
      period      = 3600, periods = 1, missing = "breaching",
      description = "No data-disk snapshot has completed in 30 hours, or the agent cannot tell."
    }
    certificate-expiring = {
      metric      = "CertificateDaysLeft", statistic = "Minimum", comparison = "LessThanThreshold", threshold = 14,
      period      = 3600, periods = 1, missing = "notBreaching",
      description = "The ingress TLS certificate expires within 14 days, or the agent cannot read it."
    }
    queue-backlog = {
      metric      = "QueueBacklog", statistic = "Minimum", comparison = "GreaterThanThreshold", threshold = local.config.monitoring.queue_backlog_alert,
      period      = 300, periods = 3, missing = "notBreaching",
      description = "More jobs than monitoring.queue_backlog_alert have been waiting or running in Hot's queue for 15 minutes: workers are not keeping up."
    }
    new-dead-letters = {
      metric      = "NewDeadLetters", statistic = "Maximum", comparison = "GreaterThanThreshold", threshold = 0,
      period      = 300, periods = 1, missing = "notBreaching",
      description = "Jobs failed every attempt and were dead-lettered; the worker's logs say why."
    }
    # One data point per check, so a period can be empty. With enough real
    # points in range CloudWatch compares the newest ones, whatever `missing`
    # says, so two failed checks in a row fire across an empty period. It
    # applies only when points are few, such as a first check after a quiet
    # spell: "missing" would fire on that one failure, and would sit in
    # INSUFFICIENT_DATA where no synthetic event is set.
    synthetic-failed = {
      metric      = "SyntheticOk", statistic = "Minimum", comparison = "LessThanThreshold", threshold = 1,
      period      = 300, periods = 2, missing = "notBreaching",
      description = "The synthetic event's run has not succeeded for 10 minutes: the API, queue, workers, or database are failing end to end."
    }
    memory-pressure = {
      metric      = "MemoryUsedPercent", statistic = "Maximum", comparison = "GreaterThanThreshold", threshold = 90,
      period      = 300, periods = 3, missing = "notBreaching",
      description = "A host has used over 90% of its memory for 15 minutes; the kernel may soon kill containers."
    }
    alert-test = {
      metric      = "AlertTest", statistic = "Maximum", comparison = "GreaterThanThreshold", threshold = 0,
      period      = 60, periods = 1, missing = "notBreaching",
      description = "A test alert sent with the test-alert command; it resolves by itself. Nothing is wrong."
    }
    job-wait = {
      metric      = "JobWaitSeconds", statistic = "Minimum", comparison = "GreaterThanThreshold", threshold = local.config.monitoring.queue_wait_alert,
      period      = 300, periods = 2, missing = "notBreaching",
      description = "A job has waited longer than monitoring.queue_wait_alert seconds for a worker, for 10 minutes: workers are not keeping up."
    }
    task-wait = {
      metric      = "TaskWaitSeconds", statistic = "Minimum", comparison = "GreaterThanThreshold", threshold = local.config.monitoring.queue_wait_alert,
      period      = 300, periods = 2, missing = "notBreaching",
      description = "A task has waited longer than monitoring.queue_wait_alert seconds for a task worker, for 10 minutes: task capacity is short."
    }
  }
}
# Every alarm leaves actions_enabled to `selfhost.py maintenance`, so an apply
# during planned work, such as a resize, keeps the silence. The drift check
# therefore cannot see a forgotten `maintenance end`; `selfhost.py status` and
# `diagnostics` warn about it instead.
resource "aws_cloudwatch_metric_alarm" "hot" {
  for_each            = local.alarms
  alarm_name          = "hot-${local.config.name}-${each.key}"
  alarm_description   = each.value.description
  namespace           = "Hot/SelfHost"
  metric_name         = each.value.metric
  dimensions          = { Installation = local.config.name }
  statistic           = each.value.statistic
  comparison_operator = each.value.comparison
  threshold           = each.value.threshold
  period              = each.value.period
  evaluation_periods  = each.value.periods
  treat_missing_data  = each.value.missing
  alarm_actions       = [aws_sns_topic.alerts.arn]
  ok_actions          = [aws_sns_topic.alerts.arn]
  lifecycle { ignore_changes = [actions_enabled] }
}
resource "aws_cloudwatch_metric_alarm" "instance_impaired" {
  alarm_name          = "hot-${local.config.name}-instance-impaired"
  alarm_description   = "EC2 status checks are failing for the Hot host."
  namespace           = "AWS/EC2"
  metric_name         = "StatusCheckFailed"
  dimensions          = { InstanceId = aws_instance.host.id }
  statistic           = "Maximum"
  comparison_operator = "GreaterThanOrEqualToThreshold"
  threshold           = 1
  period              = 60
  evaluation_periods  = 5
  treat_missing_data  = "breaching"
  alarm_actions       = [aws_sns_topic.alerts.arn]
  ok_actions          = [aws_sns_topic.alerts.arn]
  lifecycle { ignore_changes = [actions_enabled] }
}
output "alert_topic_arn" { value = aws_sns_topic.alerts.arn }
# An optional monthly cost budget over everything tagged with this
# installation. AWS counts the tag only once HotInstallation is activated as a
# cost allocation tag in the billing console.
resource "aws_budgets_budget" "monthly" {
  count        = local.config.monitoring.monthly_budget > 0 ? 1 : 0
  name         = "hot-${local.config.name}"
  budget_type  = "COST"
  limit_amount = tostring(local.config.monitoring.monthly_budget)
  limit_unit   = "USD"
  time_unit    = "MONTHLY"
  cost_filter {
    name   = "TagKeyValue"
    values = [format("user:HotInstallation$%s", local.config.name)]
  }
  dynamic "notification" {
    for_each = length(local.config.monitoring.alert_emails) > 0 ? { ACTUAL = 80, FORECASTED = 100 } : {}
    content {
      notification_type          = notification.key
      comparison_operator        = "GREATER_THAN"
      threshold                  = notification.value
      threshold_type             = "PERCENTAGE"
      subscriber_email_addresses = local.config.monitoring.alert_emails
    }
  }
}

# The installation's metrics on one page.
resource "aws_cloudwatch_dashboard" "hot" {
  dashboard_name = "hot-${local.config.name}"
  dashboard_body = jsonencode({ widgets = [for index, panel in module.contract.dashboard : {
    type = "metric", x = (index % 2) * 12, y = floor(index / 2) * 6, width = 12, height = 6
    properties = {
      title   = panel.title, region = local.config.region, stat = panel.stat, period = 300, view = "timeSeries"
      metrics = [for metric in panel.metrics : ["Hot/SelfHost", metric.aws, "Installation", local.config.name]]
    }
  }] })
}

# Connections to a managed database near the size's connection budget.
resource "aws_cloudwatch_metric_alarm" "database_connections" {
  count               = local.managed_postgres ? 1 : 0
  alarm_name          = "hot-${local.config.name}-database-connections"
  alarm_description   = "PostgreSQL has had over 80% of the size's planned connections for 15 minutes. Check for connection leaks, then lower the scaling maximums or choose a larger size."
  namespace           = "AWS/RDS"
  metric_name         = "DatabaseConnections"
  dimensions          = { DBInstanceIdentifier = aws_db_instance.postgres[0].identifier }
  statistic           = "Maximum"
  comparison_operator = "GreaterThanThreshold"
  threshold           = floor(0.8 * module.contract.database_connections)
  period              = 300
  evaluation_periods  = 3
  treat_missing_data  = "notBreaching"
  alarm_actions       = [aws_sns_topic.alerts.arn]
  ok_actions          = [aws_sns_topic.alerts.arn]
  lifecycle { ignore_changes = [actions_enabled] }
}

# Disk IOPS on a managed database near gp3's baseline (3,000 IOPS below 400 GB,
# 12,000 IOPS from 400 GB). Reads and writes share that baseline, so one alarm
# watches their sum. The baseline is worked out from data.postgres.storage_gb,
# not from a disk RDS has grown since: see the alert table in infra/README.md.
resource "aws_cloudwatch_metric_alarm" "database_io" {
  count               = local.managed_postgres && local.config.monitoring.database_io_alert ? 1 : 0
  alarm_name          = "hot-${local.config.name}-database-io"
  alarm_description   = "PostgreSQL disk read and write IOPS together stayed over 80% of gp3's baseline for 15 minutes. Check slow queries and table scans. The baseline is 3,000 IOPS below 400 GB and 12,000 IOPS from 400 GB of data.postgres.storage_gb: if RDS has grown the disk to 400 GB or more, set storage_gb to its size so this alarm follows it, or raise storage_gb to 400 or more for the higher baseline."
  comparison_operator = "GreaterThanThreshold"
  threshold           = floor(0.8 * (module.contract.managed_postgres.storage_gb >= 400 ? 12000 : 3000))
  evaluation_periods  = 3
  treat_missing_data  = "notBreaching"
  metric_query {
    id          = "total"
    expression  = "read + write"
    label       = "Read and write IOPS"
    return_data = true
  }
  dynamic "metric_query" {
    for_each = { read = "ReadIOPS", write = "WriteIOPS" }
    content {
      id = metric_query.key
      metric {
        namespace   = "AWS/RDS"
        metric_name = metric_query.value
        dimensions  = { DBInstanceIdentifier = aws_db_instance.postgres[0].identifier }
        period      = 300
        stat        = "Average"
      }
    }
  }
  alarm_actions = [aws_sns_topic.alerts.arn]
  ok_actions    = [aws_sns_topic.alerts.arn]
  lifecycle { ignore_changes = [actions_enabled] }
}

# CPU utilization on a managed database sustained over 80%.
resource "aws_cloudwatch_metric_alarm" "database_cpu" {
  count               = local.managed_postgres && local.config.monitoring.database_cpu_alert ? 1 : 0
  alarm_name          = "hot-${local.config.name}-database-cpu"
  alarm_description   = "PostgreSQL CPU utilization stayed over 80% for 15 minutes. Check slow queries and active load, or choose a larger database tier."
  namespace           = "AWS/RDS"
  metric_name         = "CPUUtilization"
  dimensions          = { DBInstanceIdentifier = aws_db_instance.postgres[0].identifier }
  statistic           = "Average"
  comparison_operator = "GreaterThanThreshold"
  threshold           = 80
  period              = 300
  evaluation_periods  = 3
  treat_missing_data  = "notBreaching"
  alarm_actions       = [aws_sns_topic.alerts.arn]
  ok_actions          = [aws_sns_topic.alerts.arn]
  lifecycle { ignore_changes = [actions_enabled] }
}

# Freeable memory on a managed database sustained below 10% of its class's
# memory. Neither RDS nor CloudWatch reports a class's memory, so it is read
# from the EC2 instance type the class is named after (db.m7g.large is
# m7g.large). That follows data.postgres.tier when it is set, which the size's
# own memory would not. A class with no EC2 type of its name, such as db.x2g,
# fails the plan here: leave the alert off for one.
data "aws_ec2_instance_type" "postgres" {
  count         = local.managed_postgres && local.config.monitoring.database_memory_alert ? 1 : 0
  instance_type = trimprefix(module.contract.managed_postgres.tier, "db.")
}
resource "aws_cloudwatch_metric_alarm" "database_memory" {
  count               = local.managed_postgres && local.config.monitoring.database_memory_alert ? 1 : 0
  alarm_name          = "hot-${local.config.name}-database-memory"
  alarm_description   = "PostgreSQL freeable memory stayed below 10% of the database class's memory for 15 minutes. Check active queries, work_mem, and connection counts, or choose a larger database tier."
  namespace           = "AWS/RDS"
  metric_name         = "FreeableMemory"
  dimensions          = { DBInstanceIdentifier = aws_db_instance.postgres[0].identifier }
  statistic           = "Average"
  comparison_operator = "LessThanThreshold"
  threshold           = floor(0.1 * data.aws_ec2_instance_type.postgres[0].memory_size * 1024 * 1024)
  period              = 300
  evaluation_periods  = 3
  treat_missing_data  = "notBreaching"
  alarm_actions       = [aws_sns_topic.alerts.arn]
  ok_actions          = [aws_sns_topic.alerts.arn]
  lifecycle { ignore_changes = [actions_enabled] }
}

# Free storage space on a managed database sustained below the level at which
# RDS grows the disk by itself: 10% of allocated storage, for five minutes, and
# not within six hours of the last growth, up to max_allocated_storage. Below
# it for 15 minutes, growth is not keeping up. An alarm above that level would
# fire ahead of every routine growth. The size is data.postgres.storage_gb,
# not a disk grown since: see the alert table in infra/README.md.
resource "aws_cloudwatch_metric_alarm" "database_disk" {
  count               = local.managed_postgres && local.config.monitoring.database_disk_alert ? 1 : 0
  alarm_name          = "hot-${local.config.name}-database-disk"
  alarm_description   = "PostgreSQL free storage space stayed below 10% of data.postgres.storage_gb for 15 minutes. RDS grows the disk by itself at that level, so automatic growth is not keeping up: it has reached its ceiling of four times storage_gb, or it last grew under six hours ago. Check table bloat and retention, or raise data.postgres.storage_gb."
  namespace           = "AWS/RDS"
  metric_name         = "FreeStorageSpace"
  dimensions          = { DBInstanceIdentifier = aws_db_instance.postgres[0].identifier }
  statistic           = "Average"
  comparison_operator = "LessThanThreshold"
  threshold           = floor(0.1 * module.contract.managed_postgres.storage_gb * 1024 * 1024 * 1024)
  period              = 300
  evaluation_periods  = 3
  treat_missing_data  = "notBreaching"
  alarm_actions       = [aws_sns_topic.alerts.arn]
  ok_actions          = [aws_sns_topic.alerts.arn]
  lifecycle { ignore_changes = [actions_enabled] }
}

# CPU utilization on the host sustained over 85%.
resource "aws_cloudwatch_metric_alarm" "host_cpu" {
  count               = local.config.monitoring.host_cpu_alert ? 1 : 0
  alarm_name          = "hot-${local.config.name}-host-cpu"
  alarm_description   = "Host CPU utilization stayed over 85% for 15 minutes. Check active load and diagnostics, or choose a larger size."
  namespace           = "AWS/EC2"
  metric_name         = "CPUUtilization"
  dimensions          = { InstanceId = aws_instance.host.id }
  statistic           = "Average"
  comparison_operator = "GreaterThanThreshold"
  threshold           = 85
  period              = 300
  evaluation_periods  = 3
  treat_missing_data  = "notBreaching"
  alarm_actions       = [aws_sns_topic.alerts.arn]
  ok_actions          = [aws_sns_topic.alerts.arn]
  lifecycle { ignore_changes = [actions_enabled] }
}
