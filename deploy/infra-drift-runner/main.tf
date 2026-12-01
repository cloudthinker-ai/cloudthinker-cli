terraform {
  required_version = ">= 1.5"
  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = ">= 5.0"
    }
  }
}

variable "name" {
  type = string
}

variable "runner" {
  type = object({
    cluster                   = string
    vpc_id                    = string
    subnets                   = list(string)
    egress_prefix_list        = string
    image                     = string
    execution_role_arn        = string
    credential_secret_arn     = string
    git_deploy_key_secret_arn = optional(string, "")
    cloudthinker_url          = string
    runner_id                 = string
    state_bucket_arn          = string
    state_object_arns         = list(string)
    state_key_arn             = string
  })
}

resource "aws_cloudformation_stack" "runner" {
  name          = var.name
  template_body = file("${path.module}/cloudformation.yml")
  capabilities  = ["CAPABILITY_IAM"]
  parameters = {
    Cluster               = var.runner.cluster
    VpcId                 = var.runner.vpc_id
    Subnets               = join(",", var.runner.subnets)
    EgressPrefixList      = var.runner.egress_prefix_list
    Image                 = var.runner.image
    ExecutionRoleArn      = var.runner.execution_role_arn
    CredentialSecretArn   = var.runner.credential_secret_arn
    GitDeployKeySecretArn = var.runner.git_deploy_key_secret_arn
    CloudThinkerUrl       = var.runner.cloudthinker_url
    RunnerId              = var.runner.runner_id
    StateBucketArn        = var.runner.state_bucket_arn
    StateObjectArns       = join(",", var.runner.state_object_arns)
    StateKeyArn           = var.runner.state_key_arn
  }
}

output "task_role_arn" {
  value = aws_cloudformation_stack.runner.outputs.TaskRoleArn
}
